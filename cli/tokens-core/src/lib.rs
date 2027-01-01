#![deny(clippy::all)]

mod aggregator;
pub mod bucket_tz;
mod cc_mirror;
mod cindy;
pub mod clients;
pub mod fs_atomic;
pub mod http;
pub mod mcp;
mod message_cache;
pub mod model_normalization;
mod paseo;
pub mod paths;
pub mod pricing;
mod provider_identity;
pub mod scanner;
pub mod sessionize;
pub mod sessions;
pub mod speed;

pub use aggregator::*;
pub use bucket_tz::BucketTimezone;
pub use clients::{ClientDef, ClientId, PathRoot};
pub use scanner::*;
pub use sessionize::{
    compute_daily_active_time, compute_daily_active_time_in, compute_time_metrics, sessionize,
    SessionInterval, TimeMetrics, DEFAULT_IDLE_GAP_MS,
};
pub use sessions::{CostSource, UnifiedMessage};

use rayon::prelude::*;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Counts Claude cache entries rebuilt because they predate retention
/// provenance. Tests assert the rebuild is a one-time upgrade cost: the count
/// must stop growing once every entry carries the marker.
#[cfg(test)]
static RETENTION_PROVENANCE_REBUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Strip a CLIProxyAPI-style `(level)` reasoning-effort suffix from a model id.
///
/// Mirrors <https://help.router-for.me/configuration/thinking>: the proxy
/// strips the parentheses before routing, so for pricing lookups we treat the
/// suffix as cosmetic and resolve to the base model. Accepts the level set the
/// proxy documents (case-insensitive — callers pass the lowercased id):
/// `minimal`, `low`, `medium`, `high`, `xhigh`, `auto`, `none`. Numeric
/// thinking budgets are intentionally not handled here.
pub(crate) fn strip_parenthesized_reasoning_tier(model_id: &str) -> Option<&str> {
    let without_closing_paren = model_id.strip_suffix(')')?;
    let (base_model, tier) = without_closing_paren.rsplit_once('(')?;

    if base_model.is_empty() || base_model.trim() != base_model {
        return None;
    }

    if !matches!(
        tier,
        "minimal" | "low" | "medium" | "high" | "xhigh" | "auto" | "none"
    ) {
        return None;
    }

    Some(base_model)
}

/// Canonical model identity — the model id that leaves the machine.
///
/// This applies `modelIdPrefixesToStrip` and structural normalization, but never
/// the presentation-only `modelAliases`. Prefix removal is opt-in and affects
/// uploaded identity. Devices submitting the same usage must use the same rules.
///
/// Every path that submits, uploads, exports as raw data, or persists a model id
/// MUST use this, not [`normalize_model_for_grouping`]. A machine-local alias
/// config must never rewrite the model identity persisted server-side, or usage
/// history would fragment and fork across a user's devices.
pub fn canonical_model_id(model_id: &str) -> String {
    normalize_syntactic(model_id)
}

/// Model-name normalization: lowercase, remove a configured prefix, strip a
/// `(reasoning-tier)` suffix, strip a trailing `-YYYYMMDD` date, rewrite `.`→`-`
/// inside claude version numbers, and fold an `anthropic/claude-…` prefix.
///
/// This is the syntactic half of [`normalize_model_for_grouping`] /
/// [`canonical_model_id`]. It is also used by [`model_alias::ModelAliasResolver`]
/// to normalize configured alias keys and values into the same space, so a
/// configured alias matches its model regardless of case, dated suffix, or
/// `.`-vs-`-` spelling.
pub(crate) fn normalize_syntactic(model_id: &str) -> String {
    let mut name = model_id.to_lowercase();

    if let Some(model) = model_normalization::strip_prefix(&name) {
        name = model.to_owned();
    }

    if let Some(base_model) = strip_parenthesized_reasoning_tier(&name) {
        name = base_model.to_string();
    }
    if name.len() > 9 {
        let potential_date = &name[name.len() - 8..];
        if potential_date.chars().all(|c| c.is_ascii_digit())
            && name.as_bytes()[name.len() - 9] == b'-'
        {
            name = name[..name.len() - 9].to_string();
        }
    }

    if name.contains("claude") {
        let chars: Vec<char> = name.chars().collect();
        let mut result = String::with_capacity(name.len());
        for i in 0..chars.len() {
            if chars[i] == '.'
                && i > 0
                && i < chars.len() - 1
                && chars[i - 1].is_ascii_digit()
                && chars[i + 1].is_ascii_digit()
            {
                result.push('-');
            } else {
                result.push(chars[i]);
            }
        }
        name = result;
    }

    if let Some(canonical) = normalize_anthropic_prefixed_claude_model(&name) {
        name = canonical;
    }

    name
}

fn normalize_anthropic_prefixed_claude_model(model_id: &str) -> Option<String> {
    let rest = model_id.strip_prefix("anthropic/claude-")?;
    let mut parts = rest.split('-');
    let major = parts.next()?;
    let minor = parts.next()?;
    let family = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    if !matches!(family, "opus" | "sonnet" | "haiku") {
        return None;
    }

    Some(format!("claude-{family}-{major}-{minor}"))
}

fn retain_for_requested_clients(
    client: &str,
    model_id: &str,
    provider_id: &str,
    requested: &HashSet<&str>,
) -> bool {
    requested.contains(client)
        || (requested.contains("claude") && client.starts_with("cc-mirror/"))
        // "gjc" is a superset request: 9Router bridge data IS gjc-format, so
        // requesting gjc retains 9router-stamped messages too. The reverse is
        // intentionally NOT true — `--client 9router` must retain only
        // 9router-stamped messages, not native gjc ones.
        || (requested.contains("gjc") && client.eq_ignore_ascii_case("9router"))
        || (requested.contains("synthetic")
            && sessions::synthetic::matches_synthetic_filter(client, model_id, provider_id))
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TokenBreakdown {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
}

impl TokenBreakdown {
    /// Add every token bucket from `other`, saturating each field independently.
    ///
    /// Use this for whole-breakdown aggregation so adding a new bucket cannot
    /// silently leave one hand-written accumulation site incomplete.
    pub fn add_assign_saturating(&mut self, other: &Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }

    pub fn total(&self) -> i64 {
        // saturating so clamped (i64::MAX) buckets from a corrupt source can't
        // overflow the sum.
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.reasoning)
    }
}

impl std::ops::AddAssign<&TokenBreakdown> for TokenBreakdown {
    fn add_assign(&mut self, other: &TokenBreakdown) {
        self.add_assign_saturating(other);
    }
}

/// Database state used to resolve Devin Desktop ACP titles. The source stream
/// is deliberately absent: one lookup is valid for every Desktop file that
/// observed the same CLI database/WAL snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DevinDesktopLookupSnapshot {
    db_paths: Vec<PathBuf>,
    related_files: Vec<message_cache::RelatedFileFingerprint>,
}

type DevinDesktopLookupCache = Mutex<
    HashMap<DevinDesktopLookupSnapshot, Arc<OnceLock<sessions::devin::DevinDesktopSessionLookup>>>,
>;

/// Return the shared title lookup cell for one post-validation database
/// snapshot. The cell is placed in the map before it is initialized, allowing
/// parallel Desktop files from one snapshot to share one SQLite scan without
/// holding the map lock during that scan.
fn devin_desktop_lookup_cell_for_snapshot(
    lookup_cache: &DevinDesktopLookupCache,
    db_paths: &[PathBuf],
    fingerprint: &message_cache::SourceFingerprint,
) -> Arc<OnceLock<sessions::devin::DevinDesktopSessionLookup>> {
    let snapshot = DevinDesktopLookupSnapshot {
        db_paths: db_paths.to_vec(),
        related_files: fingerprint.related_files.clone(),
    };
    let mut lookups = lookup_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        lookups
            .entry(snapshot)
            .or_insert_with(|| Arc::new(OnceLock::new())),
    )
}

#[derive(Debug, Clone, Default)]
pub struct LocalParseOptions {
    pub home_dir: Option<String>,
    pub use_env_roots: bool,
    pub clients: Option<Vec<String>>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub year: Option<String>,
    /// Persistent scanner config loaded from `~/.config/tokens/settings.json`.
    /// Defaults to empty when callers don't care about user-configured paths.
    pub scanner_settings: scanner::ScannerSettings,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DailyTotals {
    pub tokens: i64,
    pub cost: f64,
    pub messages: i32,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ClientContribution {
    pub client: String,
    pub model_id: String,
    pub provider_id: String,
    pub tokens: TokenBreakdown,
    pub cost: f64,
    pub messages: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speed_usage: Vec<speed::SpeedUsage>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub routes: BTreeSet<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DailyContribution {
    pub date: String,
    pub totals: DailyTotals,
    pub intensity: u8,
    pub token_breakdown: TokenBreakdown,
    pub clients: Vec<ClientContribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_time_ms: Option<i64>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct YearSummary {
    pub year: String,
    pub total_tokens: i64,
    pub total_cost: f64,
    pub range_start: String,
    pub range_end: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DataSummary {
    pub total_tokens: i64,
    pub total_cost: f64,
    pub total_days: i32,
    pub active_days: i32,
    pub average_per_day: f64,
    pub max_cost_in_single_day: f64,
    pub clients: Vec<String>,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphMeta {
    pub generated_at: String,
    pub version: String,
    pub date_range_start: String,
    pub date_range_end: String,
    pub processing_time_ms: u32,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphResult {
    pub meta: GraphMeta,
    pub summary: DataSummary,
    pub years: Vec<YearSummary>,
    pub contributions: Vec<DailyContribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_metrics: Option<sessionize::TimeMetrics>,
    #[serde(skip)]
    pub unpriced_submission_usage: Vec<UnpricedSubmissionUsage>,
    /// Days whose submitted cost is only a floor because at least one
    /// token-bearing message could not be priced authoritatively.
    ///
    /// The CLI serializes these days as `totals.costIsComplete: false`. Kept
    /// outside `DailyTotals` because it is submission-only protocol metadata,
    /// not part of local report aggregation or exported historical reports.
    #[serde(skip)]
    pub incomplete_cost_dates: BTreeSet<String>,
}

/// Token-bearing usage submitted at zero cost because it cannot be priced
/// authoritatively. In a submission graph the containing day is also marked
/// cost-incomplete so the server treats that amount as a floor rather than
/// lowering a previously stored cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpricedSubmissionUsage {
    pub provider_id: String,
    pub model_id: String,
    pub message_count: usize,
    pub total_tokens: i64,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Default)]
pub struct ReportOptions {
    pub home_dir: Option<String>,
    pub use_env_roots: bool,
    pub clients: Option<Vec<String>>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub year: Option<String>,
    /// Persistent scanner config loaded from `~/.config/tokens/settings.json`.
    /// Defaults to empty when callers don't care about user-configured paths.
    pub scanner_settings: scanner::ScannerSettings,
}

/// Resolve the home directory every `from_dir`-style parser scans from.
///
/// An explicit `--home` always wins. Everything else goes through
/// [`crate::paths::home_dir`], which is the *only* place allowed to read
/// `$HOME`.
///
/// Reading `$HOME` here directly — as this used to — defeated that resolver
/// entirely, because the raw read ran first and always won. On Windows a Git
/// Bash `HOME=/home/user` therefore still reached every caller, and `Path`
/// resolves that against the current drive, so the model/monthly/hourly
/// reports and local parsing scanned `C:\home\user` instead of the real
/// profile — precisely the case `paths::home_dir` was written to prevent. An
/// exported-but-empty `HOME` was worse: it produced `Ok("")`, and the
/// `format!("{home}/...")` joins downstream turned that into absolute scans
/// from the filesystem root.
pub fn get_home_dir_string(home_dir_option: &Option<String>) -> Result<String, String> {
    home_dir_option
        .clone()
        .or_else(|| crate::paths::home_dir().map(|p| p.to_string_lossy().into_owned()))
        .ok_or_else(|| {
            "HOME directory not specified and could not determine home directory".to_string()
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceCachePolicy {
    Persistent,
    InMemory,
}

#[cfg(test)]
fn parse_all_messages_with_pricing_with_env_strategy(
    home_dir: &str,
    clients: &[String],
    pricing: Option<&pricing::PricingService>,
    use_env_roots: bool,
    scanner_settings: &scanner::ScannerSettings,
) -> Vec<UnifiedMessage> {
    parse_all_messages_with_pricing_with_cache_policy(
        home_dir,
        clients,
        pricing,
        use_env_roots,
        scanner_settings,
        SourceCachePolicy::Persistent,
    )
}

/// True when a legacy OpenCode JSON file has already been read out of SQLite.
///
/// OpenCode 1.2+ migrated `storage/message/<session>/<message id>.json` into
/// the `message` table, but it leaves the JSON tree in place afterwards. Both
/// lanes are scanned and the SQLite lane runs first, so every migrated file is
/// parsed only for its message to be dropped by the dedup filter that follows.
///
/// The file stem is the message id and its parent directory is the session id.
/// Requiring both preserves the pre-open migration fast path from #1209 while
/// preventing an id-less file in another session from being suppressed merely
/// because its local filename matches an unrelated SQLite id (#1198).
fn opencode_json_superseded_by_sqlite(
    path: &Path,
    sqlite_locations: &HashMap<String, HashSet<String>>,
) -> bool {
    let Some(message_id) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    let Some(session_id) = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
    else {
        return false;
    };

    sqlite_locations
        .get(session_id)
        .is_some_and(|message_ids| message_ids.contains(message_id))
}

/// Receives fully-transformed messages as each client lane finishes, so the
/// parse never has to hold every lane's messages at once.
///
/// The parse used to accumulate ~1M `UnifiedMessage` into one `Vec` and hand it
/// back whole, which made peak memory the *sum* of every client lane (#1209).
/// Draining into a sink between lanes makes it the *largest* lane instead.
/// Callers that genuinely want the whole vector still get one: `Vec` is a sink.
trait MessageSink {
    fn accept(&mut self, message: UnifiedMessage);
}

impl MessageSink for Vec<UnifiedMessage> {
    fn accept(&mut self, message: UnifiedMessage) {
        self.push(message);
    }
}

/// Inputs for the three whole-set passes that used to run once at the end of
/// the parse. Each is stateless per message, so applying them at flush time is
/// equivalent to applying them to the finished vector -- and it lets messages
/// be released a lane at a time.
/// The Codex turns the rollouts read in one scan recorded usage for.
///
/// OpenClaw mirrors every turn it runs through Codex app-server into its own
/// transcript as one row keyed by `(thread id, turn id)` with only the last
/// response's usage. The openclaw lane drops such a row when a rollout read
/// in this scan holds that turn — the rollout is the complete record — and
/// keeps it otherwise, because then it is the only record. Coverage is per
/// turn: a rollout that is truncated, or that a concurrent append extended
/// after it was read, does not stand in for the turns it lacks.
#[derive(Debug, Default)]
struct RecordedCodexTurns {
    /// Thread id -> the turn ids its rollout recorded usage under.
    turns: HashMap<String, HashSet<String>>,
    /// Threads whose rollout carries no turn ids (written before Codex
    /// stamped `turn_id` on `turn_context`); they can only be matched
    /// thread-wide, which is all such a rollout allows.
    whole_threads: HashSet<String>,
}

impl RecordedCodexTurns {
    /// Note that `thread`'s rollout emitted usage, `coverage` saying for
    /// which turns. Call only when it did emit some: an empty coverage is
    /// read as "usage without turn ids", not as "no usage".
    ///
    /// A rollout that mixes turns with ids and turns without (resumed under
    /// an older Codex) is matched thread-wide too, deliberately. Its id-less
    /// turns are in the file, so their mirror rows should yield, and only a
    /// thread-wide match can make them; matching per turn instead would
    /// keep every id-less turn's mirror row beside the rollout's own record
    /// of it, and that double count would be permanent. What thread-wide
    /// gives up is the guard for a turn the rollout lacks, and a turn that
    /// ran after the read is picked up by the next scan.
    fn record(&mut self, thread: &str, coverage: &sessions::codex::CodexTurnCoverage) {
        if coverage.without_turn_id || coverage.turn_ids.is_empty() {
            self.whole_threads.insert(thread.to_string());
        } else {
            self.turns
                .entry(thread.to_string())
                .or_default()
                .extend(coverage.turn_ids.iter().cloned());
        }
    }

    /// True when a rollout read in this scan recorded the turn a mirror row
    /// describes. A row that names no turn is covered only thread-wide.
    fn covers(&self, thread: &str, turn: Option<&str>) -> bool {
        self.whole_threads.contains(thread)
            || turn.is_some_and(|turn| {
                self.turns
                    .get(thread)
                    .is_some_and(|turns| turns.contains(turn))
            })
    }
}

struct FlushContext<'a> {
    include_all: bool,
    requested: HashSet<&'a str>,
    include_synthetic: bool,
    /// Re-keys every message onto the device's pinned bucketing timezone.
    ///
    /// The parsers derive `date` from `chrono::Local`, read afresh on every
    /// scan, so which day a message lands in moves when the machine's zone
    /// does. Fixing the day key here is what a rescan cannot then move.
    ///
    /// `Some` only when a zone is pinned: an unpinned device must report
    /// exactly what it reported before, so the pass is skipped rather than
    /// re-derived through `Local`.
    ///
    /// This used to be a whole-corpus `rebucket_days` pass that deliberately
    /// ran *after* `save_if_dirty`. Flushing per lane necessarily re-keys most
    /// messages before that write, which stays correct because a
    /// `CachedSourceEntry` owns its own payload -- re-keying a drained message
    /// cannot reach one -- and because `refresh_derived_fields` re-derives
    /// `date` on every cache load, so no cached entry can carry a stale day
    /// key regardless of when it was written.
    timezone: Option<bucket_tz::BucketTimezone>,
}

/// Drain `buffer` into `sink`, applying the tail passes to each message.
///
/// The order is load-bearing and matches the original tail: filter BEFORE
/// normalization, so `retain_for_requested_clients` still sees the original
/// model/provider prefixes that `is_synthetic_gateway` relies on.
fn flush_lane<S: MessageSink>(
    buffer: &mut Vec<UnifiedMessage>,
    context: &FlushContext<'_>,
    sink: &mut S,
) {
    for message in buffer.drain(..) {
        flush_message(message, context, sink);
    }
}

/// Apply the parse tail to one message and release it into the consumer.
///
/// Most parsers still hand back a lane buffer, but sources with their own
/// streaming boundary can call this directly without rebuilding that buffer.
fn flush_message<S: MessageSink>(
    mut message: UnifiedMessage,
    context: &FlushContext<'_>,
    sink: &mut S,
) {
    if !context.include_all
        && !retain_for_requested_clients(
            &message.client,
            &message.model_id,
            &message.provider_id,
            &context.requested,
        )
    {
        return;
    }

    if context.include_synthetic {
        sessions::synthetic::normalize_synthetic_gateway_fields(
            &mut message.model_id,
            &mut message.provider_id,
        );
    }

    if let Some(timezone) = &context.timezone {
        message.rebucket_date(timezone);
    }

    sink.accept(message);
}

fn parse_all_messages_with_pricing_with_cache_policy(
    home_dir: &str,
    clients: &[String],
    pricing: Option<&pricing::PricingService>,
    use_env_roots: bool,
    scanner_settings: &scanner::ScannerSettings,
    cache_policy: SourceCachePolicy,
) -> Vec<UnifiedMessage> {
    let mut messages: Vec<UnifiedMessage> = Vec::new();
    parse_all_messages_streaming(
        home_dir,
        clients,
        pricing,
        use_env_roots,
        scanner_settings,
        cache_policy,
        &mut messages,
    );
    messages
}

fn parse_all_messages_streaming<S: MessageSink>(
    home_dir: &str,
    clients: &[String],
    pricing: Option<&pricing::PricingService>,
    use_env_roots: bool,
    scanner_settings: &scanner::ScannerSettings,
    cache_policy: SourceCachePolicy,
    sink: &mut S,
) {
    #[derive(Debug)]
    struct CachedParseOutcome {
        messages: Vec<UnifiedMessage>,
        retained_message_keys: HashSet<String>,
        cache_entry: Option<message_cache::CachedSourceEntry>,
        invalidate_cache: bool,
    }

    fn apply_pricing_to_messages(
        messages: &mut [UnifiedMessage],
        pricing: Option<&pricing::PricingService>,
    ) {
        for message in messages {
            message.refresh_derived_fields();
            apply_pricing_if_available(message, pricing);
        }
    }

    /// Takes the entry's messages by value: the cache handed this entry to
    /// its one consumer (see `SourceMessageCache::take`), so cloning here
    /// would put a second copy of the transcript alongside the first for no
    /// reason.
    fn cached_messages(
        cached: message_cache::CachedSourceEntry,
        pricing: Option<&pricing::PricingService>,
    ) -> Vec<UnifiedMessage> {
        let mut messages = cached.messages;
        apply_pricing_to_messages(&mut messages, pricing);
        messages
    }

    /// A Codex rollout's messages, and the turns they came from (see
    /// [`sessions::codex::CodexTurnCoverage`]). The coverage rides beside the
    /// outcome rather than on its messages because it is a property of the
    /// file: the openclaw lane matches OpenClaw's per-turn mirror rows against
    /// it whether the messages were parsed just now or served from the cache.
    /// Reconcile inherited usage across this scan, never in the cached rows.
    type CodexSourceOutcome = (CachedParseOutcome, sessions::codex::CodexParseState);

    fn parse_full_log_source(
        path: &Path,
        pricing: Option<&pricing::PricingService>,
        is_headless: bool,
    ) -> CodexSourceOutcome {
        let fallback_timestamp = sessions::utils::file_modified_timestamp_ms(path);
        let parsed = sessions::codex::parse_codex_file_incremental(
            path,
            0,
            sessions::codex::CodexParseState::default(),
        );
        let messages = finalize_codex_messages(
            parsed.messages.clone(),
            pricing,
            is_headless,
            &parsed.fallback_timestamp_indices,
            fallback_timestamp,
        );
        if !parsed.parse_succeeded || parsed.unresolved_model_events {
            return (
                CachedParseOutcome {
                    messages,
                    retained_message_keys: HashSet::new(),
                    cache_entry: None,
                    invalidate_cache: false,
                },
                parsed.state,
            );
        }

        let cache_entry = build_codex_cache_entry(
            path,
            parsed.messages,
            parsed.consumed_offset,
            parsed.state.clone(),
            parsed.fallback_timestamp_indices,
        );

        (
            CachedParseOutcome {
                messages,
                retained_message_keys: HashSet::new(),
                cache_entry,
                invalidate_cache: false,
            },
            parsed.state,
        )
    }

    fn finalize_codex_messages(
        mut messages: Vec<UnifiedMessage>,
        pricing: Option<&pricing::PricingService>,
        is_headless: bool,
        fallback_timestamp_indices: &[usize],
        fallback_timestamp: i64,
    ) -> Vec<UnifiedMessage> {
        for index in fallback_timestamp_indices {
            if let Some(message) = messages.get_mut(*index) {
                message.set_timestamp(fallback_timestamp);
            }
        }
        apply_pricing_to_messages(&mut messages, pricing);
        for message in &mut messages {
            apply_headless_agent(message, is_headless);
        }
        messages
    }

    fn build_codex_cache_entry(
        path: &Path,
        raw_messages: Vec<UnifiedMessage>,
        consumed_offset: u64,
        state: sessions::codex::CodexParseState,
        fallback_timestamp_indices: Vec<usize>,
    ) -> Option<message_cache::CachedSourceEntry> {
        let fingerprint = message_cache::SourceFingerprint::from_path(path)?;
        let codex_incremental = if sessions::utils::is_zst_path(path) {
            // A compressed rollout is immutable and decoded whole: the parse
            // consumed decoded bytes, which never equal the archive's size on
            // disk. Record the archive as fully consumed so an unchanged file
            // is a warm hit, and any change to it reparses from the start.
            message_cache::CodexIncrementalCache {
                state,
                consumed_offset: fingerprint.size,
                ends_with_newline: true,
                prefix_hash: fingerprint.content_hash,
            }
        } else {
            if fingerprint.size != consumed_offset {
                return None;
            }
            message_cache::build_codex_incremental_cache_with_prefix_hash(
                path,
                consumed_offset,
                state,
                fingerprint.content_hash,
            )?
        };

        Some(message_cache::CachedSourceEntry::new(
            message_cache::CacheIdentity::for_client(ClientId::Codex),
            path,
            fingerprint,
            raw_messages,
            fallback_timestamp_indices,
            Some(codex_incremental),
        ))
    }

    /// What a changed source file is allowed to do to the history the cache
    /// already holds for it.
    #[derive(Clone, Copy)]
    enum HistoryRetention {
        /// The live file is the whole truth. Anything it no longer contains
        /// leaves the totals — correct for a source whose file content is a
        /// faithful record of what the client did.
        LiveFileOnly,
        /// Carry forward messages this exact file was previously observed to
        /// contain. For clients that rewrite a transcript in place.
        RetainObserved {
            /// Decides, per dedup key, whether the message may be carried
            /// forward. A retained copy outlives the bytes that produced it,
            /// so it has to keep collapsing against a live copy of the same
            /// message written anywhere else; a key that is only unique
            /// within one file cannot do that and must be dropped instead.
            /// The lane owning the key format supplies this.
            key_is_globally_stable: fn(&str) -> bool,
        },
    }

    /// Merge the messages a previous scan recorded for this exact file back
    /// into a fresh parse of it.
    ///
    /// Within this entry the live file stays authoritative for everything it
    /// still contains: a key present on both sides keeps the freshly parsed
    /// message, so a corrected re-parse still wins and nothing is frozen at a
    /// stale value. Only keys the file no longer carries are carried forward.
    /// Across entries the Claude lane separately carries the returned key set,
    /// so cross-file dedup can merge a retained partial with a completed live
    /// replay instead of depending on lexical path order.
    ///
    /// Messages without a dedup key are never retained. The key is what lets a
    /// later scan recognise the message as already-seen; re-emitting an
    /// unkeyed one would double count it the moment the file regained it. Keys
    /// that `key_is_globally_stable` rejects are dropped for the same reason:
    /// they would never collapse against a live copy elsewhere.
    fn retain_observed_messages(
        parsed: &mut Vec<UnifiedMessage>,
        cached: &[UnifiedMessage],
        key_is_globally_stable: fn(&str) -> bool,
    ) -> HashSet<String> {
        let mut seen: HashSet<String> = parsed
            .iter()
            .filter_map(|message| message.dedup_key.clone())
            .collect();

        let mut retained = HashSet::new();
        for message in cached {
            let Some(key) = message.dedup_key.as_ref() else {
                continue;
            };
            if !key_is_globally_stable(key) {
                continue;
            }
            if seen.insert(key.clone()) {
                parsed.push(message.clone());
                retained.insert(key.clone());
            }
        }
        retained
    }

    fn load_or_parse_source_with_fingerprint_and_policy<F, FingerprintFn>(
        identity: message_cache::CacheIdentity,
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        history: HistoryRetention,
        fingerprint_from_path: FingerprintFn,
        parse: F,
    ) -> CachedParseOutcome
    where
        F: Fn(&Path, Option<&message_cache::SourceFingerprint>) -> (Vec<UnifiedMessage>, bool),
        FingerprintFn: Fn(
            &Path,
            Option<&message_cache::SourceFingerprint>,
        ) -> Option<message_cache::FingerprintStatus>,
    {
        let mut cached = source_cache.take(identity, path);
        // An entry written before retention provenance existed cannot say
        // which of its rows the live transcript already dropped, so serving it
        // warm presents a retained copy of a response as a live one — and the
        // live copy of that same response in a forked transcript then loses
        // the merge, freezing the stale model attribution and the cost priced
        // from it. Rebuild those entries by taking the ordinary re-parse path
        // once: it re-derives the retained set from the live bytes and writes
        // the entry back with the provenance marker, so the next scan is a
        // plain warm hit.
        let rebuild_retention_provenance = cached
            .as_ref()
            .is_some_and(message_cache::CachedSourceEntry::needs_retention_provenance_migration);
        #[cfg(test)]
        if rebuild_retention_provenance {
            RETENTION_PROVENANCE_REBUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let Some(fingerprint_status) =
            fingerprint_from_path(path, cached.as_ref().map(|entry| &entry.fingerprint))
        else {
            let (mut messages, _) = parse(path, None);
            apply_pricing_to_messages(&mut messages, pricing);
            return CachedParseOutcome {
                messages,
                retained_message_keys: HashSet::new(),
                cache_entry: None,
                invalidate_cache: false,
            };
        };

        let fingerprint = match fingerprint_status {
            message_cache::FingerprintStatus::Unchanged => {
                let Some(entry) = cached.take() else {
                    unreachable!("an uncached source always builds a complete fingerprint")
                };
                if !rebuild_retention_provenance && !entry.messages.is_empty() {
                    let retained_message_keys = entry.retained_message_keys();
                    return CachedParseOutcome {
                        messages: cached_messages(entry, pricing),
                        retained_message_keys,
                        cache_entry: None,
                        invalidate_cache: false,
                    };
                }
                let fingerprint = entry.fingerprint.clone();
                cached = Some(entry);
                fingerprint
            }
            message_cache::FingerprintStatus::Changed(fingerprint) => fingerprint,
        };

        if let Some(entry) = cached.take() {
            if !rebuild_retention_provenance
                && entry.fingerprint == fingerprint
                && !entry.messages.is_empty()
            {
                let retained_message_keys = entry.retained_message_keys();
                return CachedParseOutcome {
                    messages: cached_messages(entry, pricing),
                    retained_message_keys,
                    cache_entry: None,
                    invalidate_cache: false,
                };
            }
            cached = Some(entry);
        }

        let (mut messages, cacheable) = parse(path, Some(&fingerprint));
        // Reaching here means the file changed under a cache entry we still
        // hold. For a source that rewrites transcripts in place that is not
        // only "new content appeared" — it can also be "already-published
        // messages disappeared", and recomputing purely from the live bytes
        // would retire them from history (#994). Only merge when the parse is
        // cacheable: an untrustworthy parse must not be used to synthesise an
        // entry, and the caller invalidates on that path anyway.
        let mut retained_message_keys = HashSet::new();
        if let HistoryRetention::RetainObserved {
            key_is_globally_stable,
        } = history
        {
            if cacheable {
                if let Some(cached) = cached.as_ref() {
                    retained_message_keys = retain_observed_messages(
                        &mut messages,
                        &cached.messages,
                        key_is_globally_stable,
                    );
                }
            }
        }
        let cache_entry = if messages.is_empty() || !cacheable {
            None
        } else {
            Some(match history {
                HistoryRetention::LiveFileOnly => message_cache::CachedSourceEntry::new(
                    identity,
                    path,
                    fingerprint,
                    messages.clone(),
                    Vec::new(),
                    None,
                ),
                HistoryRetention::RetainObserved { .. } => {
                    message_cache::CachedSourceEntry::new_with_retained_message_keys(
                        identity,
                        path,
                        fingerprint,
                        messages.clone(),
                        &retained_message_keys,
                    )
                }
            })
        };
        apply_pricing_to_messages(&mut messages, pricing);

        CachedParseOutcome {
            messages,
            retained_message_keys,
            cache_entry,
            invalidate_cache: !cacheable,
        }
    }

    fn load_or_parse_source_with_fingerprint<F, FingerprintFn>(
        identity: message_cache::CacheIdentity,
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        fingerprint_from_path: FingerprintFn,
        parse: F,
    ) -> CachedParseOutcome
    where
        F: Fn(&Path) -> Vec<UnifiedMessage>,
        FingerprintFn: Fn(
            &Path,
            Option<&message_cache::SourceFingerprint>,
        ) -> Option<message_cache::FingerprintStatus>,
    {
        load_or_parse_source_with_fingerprint_and_policy(
            identity,
            path,
            source_cache,
            pricing,
            HistoryRetention::LiveFileOnly,
            fingerprint_from_path,
            |path, _| (parse(path), true),
        )
    }

    /// Same as `load_or_parse_source_with_fingerprint`, for clients that
    /// rewrite an existing transcript instead of only appending to it.
    ///
    /// Scoped deliberately rather than made the default. Retention is only
    /// sound where a message carries a dedup key that identifies it by
    /// content across files, because the retained copy has to collapse
    /// against any live copy of the same message elsewhere. Sources keyed by
    /// file position or by a per-scan ordinal do not qualify and would double
    /// count, and neither do some keys inside an otherwise-qualifying lane —
    /// hence `key_is_globally_stable` rather than a blanket per-client
    /// promise.
    fn load_or_parse_source_with_fingerprint_retaining_history<F, FingerprintFn>(
        identity: message_cache::CacheIdentity,
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        key_is_globally_stable: fn(&str) -> bool,
        fingerprint_from_path: FingerprintFn,
        parse: F,
    ) -> CachedParseOutcome
    where
        F: Fn(&Path) -> Vec<UnifiedMessage>,
        FingerprintFn: Fn(
            &Path,
            Option<&message_cache::SourceFingerprint>,
        ) -> Option<message_cache::FingerprintStatus>,
    {
        load_or_parse_source_with_fingerprint_and_policy(
            identity,
            path,
            source_cache,
            pricing,
            HistoryRetention::RetainObserved {
                key_is_globally_stable,
            },
            fingerprint_from_path,
            |path, _| (parse(path), true),
        )
    }

    fn load_or_parse_source_with_fingerprint_context<F, FingerprintFn>(
        identity: message_cache::CacheIdentity,
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        fingerprint_from_path: FingerprintFn,
        parse: F,
    ) -> CachedParseOutcome
    where
        F: Fn(&Path, Option<&message_cache::SourceFingerprint>) -> Vec<UnifiedMessage>,
        FingerprintFn: Fn(
            &Path,
            Option<&message_cache::SourceFingerprint>,
        ) -> Option<message_cache::FingerprintStatus>,
    {
        load_or_parse_source_with_fingerprint_and_policy(
            identity,
            path,
            source_cache,
            pricing,
            HistoryRetention::LiveFileOnly,
            fingerprint_from_path,
            |path, fingerprint| (parse(path, fingerprint), true),
        )
    }

    fn load_or_parse_source<F>(
        identity: message_cache::CacheIdentity,
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        parse: F,
    ) -> CachedParseOutcome
    where
        F: Fn(&Path) -> Vec<UnifiedMessage>,
    {
        load_or_parse_source_with_fingerprint(
            identity,
            path,
            source_cache,
            pricing,
            message_cache::SourceFingerprint::check_path_samples_only,
            parse,
        )
    }

    /// Parse one direct cached lane and merge it before the next lane starts.
    ///
    /// Outcomes are collected in parallel before either destination is mutated;
    /// this preserves the existing per-lane collection and post-collection cache
    /// insertion lifecycle. Callers invoke this helper in source order, so the
    /// call order also preserves the sequential lane order of the parser.
    ///
    /// The scan key and cache identity are intentionally derived from the same
    /// `ClientId`, making a same-client mapping impossible to mismatch. An
    /// asymmetric lane should use a separately named helper with its own contract.
    fn parse_cached_lane<F>(
        scan_result: &scanner::ScanResult,
        source_cache: &mut message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        all_messages: &mut Vec<UnifiedMessage>,
        scan_client: ClientId,
        parse: F,
    ) where
        F: Fn(&Path) -> Vec<UnifiedMessage> + Sync,
    {
        let cache_identity = message_cache::CacheIdentity::for_client(scan_client);
        let outcomes: Vec<CachedParseOutcome> = scan_result
            .get(scan_client)
            .par_iter()
            .map(|path| load_or_parse_source(cache_identity, path, source_cache, pricing, &parse))
            .collect();
        for outcome in outcomes {
            all_messages.extend(outcome.messages);
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            }
        }
    }

    /// Same as [`parse_cached_lane`], for a client whose source files can repeat
    /// the same event.
    ///
    /// Parsers using this lane must provide globally stable dedup keys. Those
    /// keys survive a warm cache hit, so duplicate handling behaves identically
    /// on cold and warm scans. The pass is first-wins in scan-path order: usage
    /// totals remain deterministic even if only the surviving session label can
    /// vary between equivalent copies.
    fn parse_cached_lane_deduped<F>(
        scan_result: &scanner::ScanResult,
        source_cache: &mut message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        all_messages: &mut Vec<UnifiedMessage>,
        scan_client: ClientId,
        parse: F,
    ) where
        F: Fn(&Path) -> Vec<UnifiedMessage> + Sync,
    {
        let cache_identity = message_cache::CacheIdentity::for_client(scan_client);
        let outcomes: Vec<CachedParseOutcome> = scan_result
            .get(scan_client)
            .par_iter()
            .map(|path| load_or_parse_source(cache_identity, path, source_cache, pricing, &parse))
            .collect();
        let mut seen: HashSet<String> = HashSet::new();
        for outcome in outcomes {
            all_messages.extend(
                outcome
                    .messages
                    .into_iter()
                    .filter(|message| should_keep_deduped_message(&mut seen, message)),
            );
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            }
        }
    }

    fn uncached_prime_outcome(
        mut messages: Vec<UnifiedMessage>,
        accounting: sessions::prime_agent::PrimeFileAccounting,
        pricing: Option<&pricing::PricingService>,
    ) -> (
        CachedParseOutcome,
        sessions::prime_agent::PrimeFileAccounting,
    ) {
        apply_pricing_to_messages(&mut messages, pricing);
        (
            CachedParseOutcome {
                messages,
                retained_message_keys: HashSet::new(),
                cache_entry: None,
                invalidate_cache: false,
            },
            accounting,
        )
    }

    fn parse_stable_prime_source(
        path: &Path,
        identity: message_cache::CacheIdentity,
        mut fingerprint_before: message_cache::SourceFingerprint,
        pricing: Option<&pricing::PricingService>,
    ) -> (
        CachedParseOutcome,
        sessions::prime_agent::PrimeFileAccounting,
    ) {
        const MAX_STABLE_PARSE_ATTEMPTS: usize = 2;

        let mut last_parse = None;
        for _ in 0..MAX_STABLE_PARSE_ATTEMPTS {
            #[cfg(test)]
            sessions::prime_agent::run_stable_parse_test_hook(path);

            // Both views come from this one decoded record stream. Exact hashes
            // on either side ensure that the pair is only cached when the bytes
            // stayed at the fingerprint under which the entry is stored.
            let parsed = sessions::prime_agent::parse_prime_agent_file_with_accounting(path);
            let Some(fingerprint_after) = message_cache::SourceFingerprint::from_path(path) else {
                return uncached_prime_outcome(parsed.0, parsed.1, pricing);
            };
            if fingerprint_after == fingerprint_before {
                let (mut messages, accounting) = parsed;
                let cache_entry = (!messages.is_empty()).then(|| {
                    message_cache::CachedSourceEntry::new(
                        identity,
                        path,
                        fingerprint_after,
                        messages.clone(),
                        Vec::new(),
                        None,
                    )
                    .with_prime_accounting(accounting.clone())
                });
                apply_pricing_to_messages(&mut messages, pricing);
                return (
                    CachedParseOutcome {
                        messages,
                        retained_message_keys: HashSet::new(),
                        cache_entry,
                        invalidate_cache: false,
                    },
                    accounting,
                );
            }

            fingerprint_before = fingerprint_after;
            last_parse = Some(parsed);
        }

        // A continuously rewritten file still yields a coherent messages +
        // accounting pair from one pass, but no cache entry may claim that pair
        // belongs to either exact fingerprint observed around the read.
        let (messages, accounting) = last_parse.expect("the retry bound is non-zero");
        uncached_prime_outcome(messages, accounting, pricing)
    }

    fn load_or_parse_prime_source(
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
    ) -> (
        CachedParseOutcome,
        sessions::prime_agent::PrimeFileAccounting,
    ) {
        let identity = message_cache::CacheIdentity::for_client(ClientId::PrimeAgent);
        let cached = source_cache.take(identity, path);
        let Some(fingerprint_status) = message_cache::SourceFingerprint::check_path(
            path,
            cached.as_ref().map(|entry| &entry.fingerprint),
        ) else {
            let (messages, accounting) =
                sessions::prime_agent::parse_prime_agent_file_with_accounting(path);
            return uncached_prime_outcome(messages, accounting, pricing);
        };

        let mut fingerprint = match fingerprint_status {
            message_cache::FingerprintStatus::Unchanged => cached
                .as_ref()
                .expect("an uncached source always builds a complete fingerprint")
                .fingerprint
                .clone(),
            message_cache::FingerprintStatus::Changed(fingerprint) => fingerprint,
        };

        if let Some(cached) = cached {
            if cached.fingerprint == fingerprint && !cached.messages.is_empty() {
                if let Some(accounting) = cached.prime_accounting.clone() {
                    // Prime's accounting is byte-coupled to its messages. Warm
                    // v5 scans therefore hash the complete transcript before a
                    // hit, while still avoiding JSON decode and accounting walk.
                    match message_cache::SourceFingerprint::from_path(path) {
                        Some(refreshed) if refreshed == cached.fingerprint => {
                            return (
                                CachedParseOutcome {
                                    messages: cached_messages(cached, pricing),
                                    retained_message_keys: HashSet::new(),
                                    cache_entry: None,
                                    invalidate_cache: false,
                                },
                                accounting,
                            );
                        }
                        Some(refreshed) => fingerprint = refreshed,
                        None => {
                            let (messages, accounting) =
                                sessions::prime_agent::parse_prime_agent_file_with_accounting(path);
                            return uncached_prime_outcome(messages, accounting, pricing);
                        }
                    }
                } else {
                    // Version-4 entries already contain valid messages but predate
                    // Prime accounting metadata. Decode just the accounting view
                    // once, but never combine it with those messages until the
                    // fingerprint is revalidated with a full content hash: the
                    // file can change between the first bounded-sample check and
                    // this second transcript read, including outside sample windows.
                    #[cfg(test)]
                    sessions::prime_agent::run_accounting_backfill_test_hook(path);
                    let accounting = sessions::prime_agent::analyze_prime_agent_accounting(
                        path,
                        &cached.messages,
                    );
                    match message_cache::SourceFingerprint::from_path(path) {
                        Some(refreshed) if refreshed == fingerprint => {
                            let cache_entry =
                                cached.clone().with_prime_accounting(accounting.clone());
                            return (
                                CachedParseOutcome {
                                    messages: cached_messages(cached, pricing),
                                    retained_message_keys: HashSet::new(),
                                    cache_entry: Some(cache_entry),
                                    invalidate_cache: false,
                                },
                                accounting,
                            );
                        }
                        Some(refreshed) => fingerprint = refreshed,
                        None => {
                            let (messages, accounting) =
                                sessions::prime_agent::parse_prime_agent_file_with_accounting(path);
                            return uncached_prime_outcome(messages, accounting, pricing);
                        }
                    }
                }
            }
        }

        parse_stable_prime_source(path, identity, fingerprint, pricing)
    }

    fn load_or_parse_sqlite_source<F>(
        identity: message_cache::CacheIdentity,
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        parse: F,
    ) -> CachedParseOutcome
    where
        F: Fn(&Path) -> Vec<UnifiedMessage>,
    {
        load_or_parse_source_with_fingerprint(
            identity,
            path,
            source_cache,
            pricing,
            message_cache::SourceFingerprint::check_sqlite_path,
            parse,
        )
    }

    /// OpenCode's SQLite lane, where a warm scan reads only the rows that
    /// changed since the last one.
    ///
    /// Bespoke rather than routed through `load_or_parse_sqlite_source`: the
    /// incremental scan needs the cached *messages* to merge into, which the
    /// generic parse closure never sees, plus the mark the previous scan left
    /// on the entry. Codex has its own loader for the same reason.
    fn load_or_parse_opencode_sqlite_source(
        client: ClientId,
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
    ) -> CachedParseOutcome {
        debug_assert!(matches!(client, ClientId::OpenCode | ClientId::Zhanlu));
        let identity = message_cache::CacheIdentity::for_client(client);

        fn scan_full(
            client: ClientId,
            path: &Path,
        ) -> sessions::opencode_schema::OpenCodeSchemaScan {
            match client {
                ClientId::Zhanlu => sessions::zhanlu::scan_zhanlu_sqlite(path),
                _ => sessions::opencode::scan_opencode_sqlite(path),
            }
        }

        fn scan_incremental(
            client: ClientId,
            path: &Path,
            state: &sessions::opencode_schema::OpenCodeIncrementalState,
            cached_messages: Vec<UnifiedMessage>,
        ) -> Option<sessions::opencode_schema::OpenCodeSchemaScan> {
            match client {
                ClientId::Zhanlu => {
                    sessions::zhanlu::rescan_zhanlu_sqlite(path, state, cached_messages)
                }
                _ => sessions::opencode::rescan_opencode_sqlite(path, state, cached_messages),
            }
        }

        fn finish(
            identity: message_cache::CacheIdentity,
            path: &Path,
            fingerprint: Option<message_cache::SourceFingerprint>,
            scan: sessions::opencode_schema::OpenCodeSchemaScan,
            pricing: Option<&pricing::PricingService>,
        ) -> CachedParseOutcome {
            let mut messages = scan.messages;
            let cache_entry = match fingerprint {
                Some(fingerprint) if !messages.is_empty() => Some(
                    message_cache::CachedSourceEntry::new(
                        identity,
                        path,
                        fingerprint,
                        messages.clone(),
                        Vec::new(),
                        None,
                    )
                    .with_opencode_incremental(scan.incremental),
                ),
                _ => None,
            };
            apply_pricing_to_messages(&mut messages, pricing);
            CachedParseOutcome {
                messages,
                retained_message_keys: HashSet::new(),
                cache_entry,
                invalidate_cache: false,
            }
        }

        let mut cached = source_cache.take(identity, path);
        let Some(fingerprint_status) = message_cache::SourceFingerprint::check_sqlite_path(
            path,
            cached.as_ref().map(|entry| &entry.fingerprint),
        ) else {
            return finish(
                identity,
                path,
                None,
                scan_full(client, path),
                pricing,
            );
        };

        let fingerprint = match fingerprint_status {
            message_cache::FingerprintStatus::Unchanged => {
                let Some(entry) = cached.take() else {
                    unreachable!("an uncached source always builds a complete fingerprint")
                };
                if !entry.messages.is_empty() {
                    return CachedParseOutcome {
                        messages: cached_messages(entry, pricing),
                        retained_message_keys: HashSet::new(),
                        cache_entry: None,
                        invalidate_cache: false,
                    };
                }
                let fingerprint = entry.fingerprint.clone();
                cached = Some(entry);
                fingerprint
            }
            message_cache::FingerprintStatus::Changed(fingerprint) => fingerprint,
        };

        if let Some(entry) = cached {
            if entry.fingerprint == fingerprint && !entry.messages.is_empty() {
                return CachedParseOutcome {
                    messages: cached_messages(entry, pricing),
                    retained_message_keys: HashSet::new(),
                    cache_entry: None,
                    invalidate_cache: false,
                };
            }

            // The database changed under an entry that recorded how far the
            // last scan got. Read just the delta; the rescan itself decides
            // whether that is still sound and says so by returning `None`.
            if let (Some(state), false) = (
                entry.opencode_incremental.as_ref(),
                entry.messages.is_empty(),
            ) {
                let state = state.clone();
                if let Some(scan) =
                    scan_incremental(client, path, &state, entry.messages)
                {
                    return finish(identity, path, Some(fingerprint), scan, pricing);
                }
            }
        }

        finish(
            identity,
            path,
            Some(fingerprint),
            scan_full(client, path),
            pricing,
        )
    }

    fn load_or_parse_codex_source(
        path: &Path,
        source_cache: &message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
        headless_roots: &[PathBuf],
    ) -> CodexSourceOutcome {
        let identity = message_cache::CacheIdentity::for_client(ClientId::Codex);
        let is_headless = is_headless_path(path, headless_roots);
        let cached = source_cache.take(identity, path);
        if cached.is_none() {
            // The post-parse cache build computes the authoritative fingerprint
            // after reading the file. Avoid hashing an uncached source here
            // only to discard that digest before parsing it.
            return parse_full_log_source(path, pricing, is_headless);
        }
        let Some(fingerprint_status) = message_cache::SourceFingerprint::check_path(
            path,
            cached.as_ref().map(|entry| &entry.fingerprint),
        ) else {
            return parse_full_log_source(path, pricing, is_headless);
        };
        let fingerprint = match fingerprint_status {
            message_cache::FingerprintStatus::Unchanged => cached
                .as_ref()
                .expect("an uncached source always builds a complete fingerprint")
                .fingerprint
                .clone(),
            message_cache::FingerprintStatus::Changed(fingerprint) => fingerprint,
        };
        let fallback_timestamp = sessions::utils::file_modified_timestamp_ms(path);

        if let Some(cached) = cached {
            let reparse_from_start = |invalidate_cache: bool| {
                let (mut outcome, state) = parse_full_log_source(path, pricing, is_headless);
                outcome.invalidate_cache = invalidate_cache && outcome.cache_entry.is_none();
                (outcome, state)
            };

            if cached.fingerprint == fingerprint {
                if message_cache::codex_cache_entry_matches_fingerprint(&cached, &fingerprint) {
                    let state = cached
                        .codex_incremental
                        .map(|incremental| incremental.state)
                        .unwrap_or_default();
                    return (
                        CachedParseOutcome {
                            messages: finalize_codex_messages(
                                cached.messages,
                                pricing,
                                is_headless,
                                &cached.fallback_timestamp_indices,
                                fallback_timestamp,
                            ),
                            retained_message_keys: HashSet::new(),
                            cache_entry: None,
                            invalidate_cache: false,
                        },
                        state,
                    );
                }

                return reparse_from_start(true);
            }

            // A changed archive cannot be resumed at a byte offset: its
            // compressed bytes are not the transcript's. Reparse it whole.
            if let Some(codex_incremental) = cached
                .codex_incremental
                .as_ref()
                .filter(|_| !sessions::utils::is_zst_path(path))
            {
                if fingerprint.size > codex_incremental.consumed_offset
                    && message_cache::codex_prefix_matches(path, codex_incremental)
                {
                    let parsed = sessions::codex::parse_codex_file_incremental(
                        path,
                        codex_incremental.consumed_offset,
                        codex_incremental.state.clone(),
                    );
                    if parsed.parse_succeeded && !parsed.unresolved_model_events {
                        let mut raw_messages = cached.messages.clone();
                        let mut fallback_timestamp_indices =
                            cached.fallback_timestamp_indices.clone();
                        let existing_len = raw_messages.len();
                        fallback_timestamp_indices.extend(
                            parsed
                                .fallback_timestamp_indices
                                .iter()
                                .map(|index| existing_len + index),
                        );
                        raw_messages.extend(parsed.messages);
                        let cache_entry = build_codex_cache_entry(
                            path,
                            raw_messages.clone(),
                            parsed.consumed_offset,
                            parsed.state.clone(),
                            fallback_timestamp_indices.clone(),
                        );
                        if let Some(cache_entry) = cache_entry {
                            let messages = finalize_codex_messages(
                                raw_messages,
                                pricing,
                                is_headless,
                                &fallback_timestamp_indices,
                                fallback_timestamp,
                            );

                            return (
                                CachedParseOutcome {
                                    messages,
                                    retained_message_keys: HashSet::new(),
                                    cache_entry: Some(cache_entry),
                                    invalidate_cache: false,
                                },
                                parsed.state,
                            );
                        }
                    }
                }
            }

            return reparse_from_start(true);
        }

        unreachable!("uncached Codex sources return before fingerprint validation")
    }

    const OPENCODE_CLAUDE_FALLBACK_WINDOW_MS: i64 = 10 * 60 * 1000;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct ClaudeAgentTurnKey {
        input: i64,
        output_total: i64,
        cache_read: i64,
        cache_write: i64,
    }

    impl ClaudeAgentTurnKey {
        fn from_message(message: &UnifiedMessage) -> Option<Self> {
            let output_total = message
                .tokens
                .output
                .saturating_add(message.tokens.reasoning);
            let total = message
                .tokens
                .input
                .saturating_add(output_total)
                .saturating_add(message.tokens.cache_read)
                .saturating_add(message.tokens.cache_write);
            if total <= 0 {
                return None;
            }
            Some(Self {
                input: message.tokens.input,
                output_total,
                cache_read: message.tokens.cache_read,
                cache_write: message.tokens.cache_write,
            })
        }
    }

    fn parse_claude_lane(
        scan_result: &scanner::ScanResult,
        home_dir: &str,
        source_cache: &mut message_cache::SourceMessageCache,
        pricing: Option<&pricing::PricingService>,
    ) -> Vec<UnifiedMessage> {
        let claude_home = PathBuf::from(home_dir);
        let claude_outcomes: Vec<CachedParseOutcome> = scan_result
            .get(ClientId::Claude)
            .par_iter()
            .map(|path| {
                // Claude Code rewrites a transcript in place on resume/compact,
                // so a file can lose assistant turns it already published. The
                // retaining loader keeps those turns in the cache entry for as
                // long as the file itself exists; deleting the transcript still
                // drops them via `prune_missing_files`, which is what makes local
                // disk remain the source of truth.
                //
                // Only assistant turns are eligible: their `messageId:requestId`
                // key comes from the API response, so a retained copy still
                // collapses against the same turn replayed into a forked
                // transcript. Tool-result keys embed the transcript's file stem
                // and would not — see `dedup_key_is_globally_stable`.
                load_or_parse_source_with_fingerprint_retaining_history(
                    message_cache::CacheIdentity::for_client(ClientId::Claude),
                    path,
                    source_cache,
                    pricing,
                    sessions::claudecode::dedup_key_is_globally_stable,
                    |path, cached| {
                        message_cache::SourceFingerprint::check_claude_code_path_with_home_samples_only(
                            path,
                            cached,
                            Some(&claude_home),
                        )
                    },
                    |path| {
                        sessions::claudecode::parse_claude_file_with_home(path, Some(&claude_home))
                    },
                )
            })
            .collect();
        let mut claude_messages: Vec<(bool, UnifiedMessage)> = Vec::new();
        let mut claude_keyed_indices: HashMap<String, usize> = HashMap::new();
        for outcome in claude_outcomes {
            for message in outcome.messages {
                let Some(key) = message.dedup_key.clone().filter(|key| !key.is_empty()) else {
                    claude_messages.push((false, message));
                    continue;
                };
                let is_retained = outcome.retained_message_keys.contains(&key);
                let Some(index) = claude_keyed_indices.get(&key).copied() else {
                    claude_keyed_indices.insert(key, claude_messages.len());
                    claude_messages.push((is_retained, message));
                    continue;
                };

                let (existing_is_retained, existing) = &mut claude_messages[index];
                merge_claude_cross_file_duplicate(
                    existing,
                    existing_is_retained,
                    message,
                    is_retained,
                    pricing,
                );
            }
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            }
        }
        claude_messages
            .into_iter()
            .map(|(_, message)| message)
            .collect()
    }

    fn index_claude_messages_for_opencode_dedup(
        messages: &[UnifiedMessage],
        session_ids: &mut HashSet<String>,
        turn_timestamps: &mut HashMap<ClaudeAgentTurnKey, Vec<i64>>,
    ) {
        for message in messages {
            if message.client != "claude" {
                continue;
            }
            if !message.session_id.is_empty() {
                session_ids.insert(message.session_id.clone());
            }
            if let Some(key) = ClaudeAgentTurnKey::from_message(message) {
                turn_timestamps
                    .entry(key)
                    .or_default()
                    .push(message.timestamp);
            }
        }
    }

    fn consume_matching_claude_turn(
        turn_timestamps: &mut HashMap<ClaudeAgentTurnKey, Vec<i64>>,
        message: &UnifiedMessage,
    ) -> bool {
        let Some(key) = ClaudeAgentTurnKey::from_message(message) else {
            return false;
        };
        let Some(timestamps) = turn_timestamps.get_mut(&key) else {
            return false;
        };
        if let Some(pos) = timestamps
            .iter()
            .position(|&ts| (ts - message.timestamp).abs() <= OPENCODE_CLAUDE_FALLBACK_WINDOW_MS)
        {
            timestamps.swap_remove(pos);
            return true;
        }
        false
    }

    let scan_result = scanner::scan_all_clients_with_scanner_settings(
        home_dir,
        clients,
        use_env_roots,
        scanner_settings,
    );
    let headless_roots = scanner::headless_roots_with_env_strategy(home_dir, use_env_roots);
    // `load` reads no shard: each namespace is deserialized the first time a
    // lane asks for one of its sources, and entries whose file is gone are
    // pruned as that namespace loads. A scan therefore pays for the clients it
    // actually reads instead of for every client the machine has ever cached.
    let mut source_cache = match cache_policy {
        SourceCachePolicy::Persistent => message_cache::SourceMessageCache::load(),
        SourceCachePolicy::InMemory => message_cache::SourceMessageCache::default(),
    };
    let mut all_messages: Vec<UnifiedMessage> = Vec::new();
    let include_all = clients.is_empty();
    let include_synthetic = include_all || clients.iter().any(|c| c == "synthetic");
    let flush_context = {
        let timezone = bucket_tz::BucketTimezone::from_scanner_settings(scanner_settings);
        FlushContext {
            include_all,
            requested: clients.iter().map(String::as_str).collect(),
            include_synthetic,
            timezone: timezone.is_pinned().then_some(timezone),
        }
    };
    let include_claude = include_synthetic || clients.iter().any(|c| c == "claude");
    let include_devin_cli = include_synthetic || clients.iter().any(|c| c == "devin-cli");
    let include_devin_desktop = include_synthetic || clients.iter().any(|c| c == "devin-desktop");
    let include_devin_cloud = include_all || clients.iter().any(|c| c == "devin-cloud");
    // Freebuff and Codebuff share the manicode scan bucket in the scanner (the
    // two parsers partition the same file set). Each product parses and counts
    // only when it was actually requested, so a codebuff-only filter cannot
    // pick up estimated Freebuff rows and vice versa.
    let include_codebuff = include_all || clients.iter().any(|c| c == "codebuff");
    let include_freebuff = include_all || clients.iter().any(|c| c == "freebuff");

    // Parse Claude Code before OpenCode so OpenCode's `claude-agent` provider
    // rows can yield to surviving local Claude Code transcripts (which carry
    // exact model IDs, pricing, and complete turn counts; missuo/tokens#152).
    let mut claude_indexed = false;
    let mut claude_session_ids: HashSet<String> = HashSet::new();
    let mut claude_turn_timestamps: HashMap<ClaudeAgentTurnKey, Vec<i64>> = HashMap::new();
    if include_claude {
        let claude_messages = parse_claude_lane(&scan_result, home_dir, &mut source_cache, pricing);
        index_claude_messages_for_opencode_dedup(
            &claude_messages,
            &mut claude_session_ids,
            &mut claude_turn_timestamps,
        );
        claude_indexed = true;
        all_messages.extend(claude_messages);
        flush_lane(&mut all_messages, &flush_context, sink);
    }

    // Parse OpenCode: prefer SQLite, collapse forked SQLite history there, then
    // suppress legacy JSON overlap by message identity.
    let mut opencode_seen: HashSet<String> = HashSet::new();
    let mut opencode_sqlite_locations: HashMap<String, HashSet<String>> = HashMap::new();
    let mut opencode_messages: Vec<UnifiedMessage> = Vec::new();

    for db_path in &scan_result.opencode_dbs {
        let CachedParseOutcome {
            messages,
            cache_entry,
            ..
        } = load_or_parse_opencode_sqlite_source(ClientId::OpenCode, db_path, &source_cache, pricing);

        // Dedup across channel-suffixed dbs: the same session can end up in
        // both `opencode.db` and `opencode-<channel>.db` if the user
        // switches channels mid-session. `discover_opencode_dbs` returns
        // paths in sorted order, so the first-seen copy is deterministic.
        for message in messages {
            if let Some(key) = message.dedup_key.as_ref() {
                opencode_sqlite_locations
                    .entry(message.session_id.clone())
                    .or_default()
                    .insert(key.clone());
                if !opencode_seen.insert(key.clone()) {
                    continue;
                }
            }
            opencode_messages.push(message);
        }

        if let Some(entry) = cache_entry {
            source_cache.insert(entry);
        }
    }

    let opencode_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::OpenCode)
        .par_iter()
        .filter(|path| !opencode_json_superseded_by_sqlite(path, &opencode_sqlite_locations))
        .filter_map(|path| {
            Some(load_or_parse_source(
                message_cache::CacheIdentity::for_client(ClientId::OpenCode),
                path,
                &source_cache,
                pricing,
                |path| {
                    sessions::opencode::parse_opencode_file(path)
                        .into_iter()
                        .collect()
                },
            ))
        })
        .collect();
    for outcome in opencode_outcomes {
        opencode_messages.extend(outcome.messages.into_iter().filter(|message| {
            message
                .dedup_key
                .as_ref()
                .is_none_or(|key| opencode_seen.insert(key.clone()))
        }));
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // Drop OpenCode `claude-agent` rows whose underlying Claude Code transcript
    // is present locally so the session is counted once under `claude` (with
    // exact model IDs and pricing), while preserving older OpenCode rows whose
    // Claude transcripts have already been cleaned up.
    let has_opencode_claude_agent = opencode_messages
        .iter()
        .any(|m| sessions::opencode::is_claude_agent_provider(&m.provider_id));
    if has_opencode_claude_agent {
        if !claude_indexed {
            let claude_lookup =
                parse_claude_lane(&scan_result, home_dir, &mut source_cache, pricing);
            index_claude_messages_for_opencode_dedup(
                &claude_lookup,
                &mut claude_session_ids,
                &mut claude_turn_timestamps,
            );
        }
        if !claude_session_ids.is_empty() || !claude_turn_timestamps.is_empty() {
            let mut native_sessions: HashMap<String, HashSet<String>> = HashMap::new();
            for db_path in &scan_result.opencode_dbs {
                for (oc_session_id, claude_ids) in
                    sessions::opencode::collect_claude_agent_native_sessions(db_path)
                {
                    native_sessions
                        .entry(oc_session_id)
                        .or_default()
                        .extend(claude_ids);
                }
            }
            opencode_messages.retain(|message| {
                if !sessions::opencode::is_claude_agent_provider(&message.provider_id) {
                    return true;
                }
                if claude_session_ids.contains(&message.session_id) {
                    return false;
                }
                if let Some(mapped_ids) = native_sessions.get(&message.session_id) {
                    return !mapped_ids
                        .iter()
                        .any(|native_id| claude_session_ids.contains(native_id));
                }
                !consume_matching_claude_turn(&mut claude_turn_timestamps, message)
            });
        }
    }
    all_messages.extend(opencode_messages);

    // Parse Zhanlu (湛卢): an OpenCode fork that keeps OpenCode's SQLite schema
    // under its own data dir (`~/.local/share/zhanlu/zhanlu*.db`). It has no
    // legacy JSON store, and its databases were never part of the OpenCode
    // lane, so no cross-client dedup is needed.
    let mut zhanlu_seen: HashSet<String> = HashSet::new();
    let mut zhanlu_messages: Vec<UnifiedMessage> = Vec::new();
    for db_path in &scan_result.zhanlu_dbs {
        let CachedParseOutcome {
            messages,
            cache_entry,
            ..
        } = load_or_parse_opencode_sqlite_source(
            ClientId::Zhanlu,
            db_path,
            &source_cache,
            pricing,
        );

        // Dedup across channel-suffixed dbs: the same session can end up in
        // both `zhanlu.db` and `zhanlu-<channel>.db` if the user switches
        // channels mid-session. `discover_zhanlu_dbs` returns paths in sorted
        // order, so the first-seen copy is deterministic.
        for message in messages {
            if let Some(key) = message.dedup_key.as_ref() {
                if !zhanlu_seen.insert(key.clone()) {
                    continue;
                }
            }
            zhanlu_messages.push(message);
        }

        if let Some(entry) = cache_entry {
            source_cache.insert(entry);
        }
    }
    all_messages.extend(zhanlu_messages);

    // Parse MiMo Code: SQLite database(s)
    // OpenCode is the largest lane; release it before MiMo Code starts.
    // `micode_indices` below stores indices into `all_messages`, so this must
    // happen before the first one is recorded -- never inside that loop.
    flush_lane(&mut all_messages, &flush_context, sink);

    let mut micode_indices: HashMap<String, usize> = HashMap::new();

    for db_path in &scan_result.micode_dbs {
        // Pass `None` so the loader does not reprice: MiMo Code carries an
        // authoritative per-message cost that unconditional repricing would
        // overwrite (and persist to the cache). Reprice only messages that had
        // no embedded cost, mirroring the gjc lane's guard.
        let CachedParseOutcome {
            messages,
            cache_entry,
            ..
        } = load_or_parse_sqlite_source(
            message_cache::CacheIdentity::for_client(ClientId::MiMoCode),
            db_path,
            &source_cache,
            None,
            sessions::micode::parse_micode_sqlite,
        );

        for mut message in messages {
            if !message.has_authoritative_cost() {
                apply_pricing_if_available(&mut message, pricing);
            }
            if let Some(key) = message.dedup_key.as_ref() {
                if let Some(index) = micode_indices.get(key).copied() {
                    if message.has_authoritative_cost()
                        && !all_messages[index].has_authoritative_cost()
                    {
                        all_messages[index].cost = message.cost;
                        all_messages[index].mark_provider_reported_cost();
                    }
                    continue;
                }
                micode_indices.insert(key.clone(), all_messages.len());
            }
            all_messages.push(message);
        }

        if let Some(entry) = cache_entry {
            source_cache.insert(entry);
        }
    }

    // MiMo Code is done indexing into `all_messages`; release it.
    flush_lane(&mut all_messages, &flush_context, sink);

    // Rollouts OpenClaw drove through Codex app-server leave the codex parser
    // tagged `openclaw` (their `session_meta.originator`); they are OpenClaw's
    // usage and go to the openclaw lane below, which owns them.
    let mut openclaw_owned_rollouts: Vec<UnifiedMessage> = Vec::new();
    // The Codex turns a rollout read in this scan recorded, whichever client
    // they count under: the OpenClaw-owned rollouts above, and threads counted
    // under `codex`. OpenClaw can resume a thread the user created in their
    // own Codex home (supervision) and mirror the turns it drives into its
    // transcript; the rollout then keeps its original originator and stays
    // codex usage, so the openclaw lane drops its mirror rows for those turns
    // rather than counting them again. A thread counts under codex only when
    // its messages survive the client filter: the scanner also walks the Codex
    // roots for an OpenClaw-only request (as lookup inputs for the hand-off),
    // and nothing is counted under codex there, so the mirror stays the record
    // of those turns. The messages themselves go to the lane buffer regardless
    // and the flush filter decides — a `synthetic` request keeps the ones a
    // synthetic gateway served, whether or not codex was asked for by name.
    let mut recorded_codex_turns = RecordedCodexTurns::default();
    let codex_outcomes: Vec<(PathBuf, CodexSourceOutcome)> = scan_result
        .get(ClientId::Codex)
        .par_iter()
        .map(|path| {
            (
                path.clone(),
                load_or_parse_codex_source(path, &source_cache, pricing, &headless_roots),
            )
        })
        .collect();
    let mut codex_seen: HashSet<String> = HashSet::new();
    let mut routes = sessions::magpie::Responses::default();
    let codex_start = all_messages.len();
    let rollout_threads = codex_rollout_threads(codex_outcomes.iter().map(|(path, _)| path));
    let mut recovered = sessions::codex::recover_orphan_usage(
        codex_outcomes
            .iter()
            .map(|(path, (_, state))| (path.as_path(), state)),
    );
    apply_pricing_to_messages(&mut recovered, pricing);
    for (path, (outcome, state)) in codex_outcomes {
        let mut turn_coverage = state.turn_coverage;
        routes.merge(std::mem::take(&mut turn_coverage.responses));
        let mut owned_thread: Option<String> = None;
        let mut counted_under_codex = false;
        for message in outcome.messages {
            if headless_capture_superseded(&message, &rollout_threads) {
                continue;
            }
            if message.client == sessions::codex::OPENCLAW_CLIENT_ID {
                if owned_thread.is_none() {
                    owned_thread = Some(message.session_id.clone());
                }
                openclaw_owned_rollouts.push(message);
            } else if should_keep_deduped_message(&mut codex_seen, &message) {
                counted_under_codex |= flush_context.include_all
                    || retain_for_requested_clients(
                        &message.client,
                        &message.model_id,
                        &message.provider_id,
                        &flush_context.requested,
                    );
                all_messages.push(message);
            }
        }
        if let Some(thread) = owned_thread {
            recorded_codex_turns.record(&thread, &turn_coverage);
        } else if counted_under_codex {
            if let Some(thread) = sessions::codex::thread_id_from_rollout_path(&path) {
                recorded_codex_turns.record(&thread, &turn_coverage);
            }
        }
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        } else if outcome.invalidate_cache {
            source_cache.remove(
                message_cache::CacheIdentity::for_client(ClientId::Codex),
                &path,
            );
        }
    }

    all_messages.extend(
        recovered
            .into_iter()
            .filter(|message| should_keep_deduped_message(&mut codex_seen, message)),
    );
    routes.resolve(
        &mut all_messages[codex_start..],
        home_dir,
        use_env_roots,
        pricing,
    );

    // Release Codex before Copilot. This has to sit ahead of the Copilot
    // lane rather than after it: the desktop/vscode blocks below scan
    // `all_messages` for `client == "copilot"` to dedup against OTEL rows, so
    // copilot's own messages must still be buffered when they run.
    flush_lane(&mut all_messages, &flush_context, sink);

    parse_cached_lane(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Copilot,
        sessions::copilot::parse_copilot_file,
    );
    if let Some(db_path) = &scan_result.copilot_desktop_db {
        let otel_sessions: HashSet<String> = all_messages
            .iter()
            .filter(|message| message.client == "copilot")
            .map(|message| message.session_id.clone())
            .collect();
        let desktop_msgs = sessions::copilot_desktop::parse_copilot_desktop_db(db_path);
        all_messages.extend(
            desktop_msgs
                .into_iter()
                .filter(|message| !otel_sessions.contains(&message.session_id))
                .map(|mut message| {
                    apply_pricing_if_available(&mut message, pricing);
                    message
                }),
        );
    }
    if !scan_result.copilot_session_state_events.is_empty() {
        // The SDK journals are the same `session-state` files the desktop lane
        // reads for its own sessions, and OTEL keys Copilot SDK spans by the
        // same session id, so a session either source already reported is
        // left to it.
        let covered_sessions: HashSet<String> = all_messages
            .iter()
            .filter(|message| message.client == "copilot")
            .map(|message| message.session_id.clone())
            .collect();
        let session_state_msgs = sessions::copilot_session_state::parse_copilot_session_state_files(
            &scan_result.copilot_session_state_events,
        );
        all_messages.extend(
            session_state_msgs
                .into_iter()
                .filter(|message| !covered_sessions.contains(&message.session_id))
                .map(|mut message| {
                    apply_pricing_if_available(&mut message, pricing);
                    message
                }),
        );
    }
    {
        let existing_dedup_keys: HashSet<String> = all_messages
            .iter()
            .filter(|m| m.client == "copilot")
            .filter_map(|m| m.dedup_key.clone())
            .collect();
        let mut existing_copilot_session_timestamps: HashMap<String, HashSet<i64>> = HashMap::new();
        for message in all_messages.iter().filter(|m| m.client == "copilot") {
            existing_copilot_session_timestamps
                .entry(message.session_id.clone())
                .or_default()
                .insert(message.timestamp);
        }

        // These are the only rows the VS Code lane consults. Once their keys
        // and timestamps are projected above, keeping the full OTEL/desktop
        // messages alive serves no purpose. Release them before parsing the
        // request-heavy source, then feed each VS Code message through the same
        // tail instead of rebuilding `all_messages`.
        flush_lane(&mut all_messages, &flush_context, sink);
        sessions::copilot_vscode::parse_copilot_vscode_sessions_into(
            &scan_result.copilot_vscode_sessions,
            &mut |mut message| {
                let key_unique = message
                    .dedup_key
                    .as_deref()
                    .is_none_or(|key| !existing_dedup_keys.contains(key));
                let session_timestamp_unique = existing_copilot_session_timestamps
                    .get(message.session_id.as_str())
                    .is_none_or(|timestamps| !timestamps.contains(&message.timestamp));
                if !key_unique || !session_timestamp_unique {
                    return;
                }

                apply_pricing_if_available(&mut message, pricing);
                flush_message(message, &flush_context, sink);
            },
        );
    }

    let gemini_outcomes: Vec<(PathBuf, CachedParseOutcome)> = scan_result
        .get(ClientId::Gemini)
        .par_iter()
        .map(|path| {
            let outcome = load_or_parse_source_with_fingerprint_and_policy(
                message_cache::CacheIdentity::for_client(ClientId::Gemini),
                path,
                &source_cache,
                pricing,
                HistoryRetention::LiveFileOnly,
                message_cache::SourceFingerprint::check_path_samples_only,
                |path, _| {
                    let parsed = sessions::gemini::parse_gemini_file_with_cache_status(path);
                    (parsed.messages, parsed.cacheable)
                },
            );
            (path.clone(), outcome)
        })
        .collect();
    for (path, outcome) in gemini_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        } else if outcome.invalidate_cache {
            source_cache.remove(
                message_cache::CacheIdentity::for_client(ClientId::Gemini),
                &path,
            );
        }
    }

    parse_cached_lane(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Cursor,
        sessions::cursor::parse_cursor_file,
    );

    let mcode_identity = message_cache::CacheIdentity::for_client(ClientId::Mcode);
    let mcode_jsonl_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Mcode)
        .par_iter()
        .map(|path| {
            load_or_parse_source(
                mcode_identity,
                path,
                &source_cache,
                pricing,
                sessions::mcode::parse_mcode_file,
            )
        })
        .collect();
    let mcode_db_outcomes: Vec<(PathBuf, CachedParseOutcome)> = scan_result
        .mcode_dbs
        .par_iter()
        .map(|db_path| {
            (
                db_path.clone(),
                load_or_parse_source_with_fingerprint_and_policy(
                    mcode_identity,
                    db_path,
                    &source_cache,
                    pricing,
                    HistoryRetention::LiveFileOnly,
                    message_cache::SourceFingerprint::check_sqlite_path,
                    |path, _| {
                        let scan = sessions::mcode::scan_mcode_sqlite(path);
                        (scan.messages, scan.complete)
                    },
                ),
            )
        })
        .collect();
    let mut mcode_seen: HashSet<String> = HashSet::new();
    // First match wins. Only the runtime row carries reported cost, reasoning
    // tokens and workspace metadata for calls also captured by headless.
    for (db_path, outcome) in mcode_db_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut mcode_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        } else if outcome.invalidate_cache {
            source_cache.remove(mcode_identity, &db_path);
        }
    }
    for outcome in mcode_jsonl_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut mcode_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    parse_cached_lane(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Warp,
        sessions::warp::parse_warp_file,
    );

    // Factory Cloud cache admission depends on identity metadata inside the
    // complete file, so it uses a full-content fingerprint rather than the
    // sampled cache fingerprint used by append-oriented transcripts.
    let factory_cloud_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::FactoryCloud)
        .par_iter()
        .filter(|path| sessions::factory_cloud::usage_cache_is_eligible(path))
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::FactoryCloud),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_factory_cloud_path,
                sessions::factory_cloud::parse_factory_cloud_file,
            )
        })
        .collect();
    let mut factory_cloud_seen: HashSet<String> = HashSet::new();
    for outcome in factory_cloud_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut factory_cloud_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let grok_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Grok)
        .par_iter()
        .map(|path| {
            // Use a Grok-aware fingerprint: legacy output depends on session
            // sidecars, while unified output reads metadata across the complete
            // sessions tree; all of those inputs must invalidate cached output.
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Grok),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_grok_path_samples_only,
                sessions::grok::parse_grok_file,
            )
        })
        .collect();
    let mut grok_files = Vec::with_capacity(grok_outcomes.len());
    for outcome in grok_outcomes {
        grok_files.push(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }
    let grok_messages = sessions::grok::deduplicate_grok_messages(
        sessions::grok::select_latest_agent_host_snapshots(grok_files),
    );
    let mut selected_grok_messages = sessions::grok::prefer_unified_log_messages(grok_messages);
    apply_pricing_to_messages(&mut selected_grok_messages, pricing);
    all_messages.extend(selected_grok_messages);

    let jcode_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Jcode)
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Jcode),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_jcode_path_samples_only,
                sessions::jcode::parse_jcode_file,
            )
        })
        .collect();
    let mut jcode_seen: HashSet<String> = HashSet::new();
    for outcome in jcode_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut jcode_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    if include_all || clients.iter().any(|c| c == "amp") {
        let mut amp = Vec::new();
        parse_cached_lane(
            &scan_result,
            &mut source_cache,
            None,
            &mut amp,
            ClientId::Amp,
            sessions::amp::parse_amp_file,
        );
        sessions::amp::reconcile_daily(
            &mut amp,
            &scanner::amp_sync_cache_root(home_dir, use_env_roots).with_file_name("daily"),
            &BucketTimezone::from_scanner_settings(scanner_settings),
        );
        apply_pricing_to_messages(&mut amp, pricing);
        all_messages.extend(amp);
    }

    let codebuff_outcomes: Vec<CachedParseOutcome> = if include_codebuff {
        scan_result
            .get(ClientId::Codebuff)
            .par_iter()
            .map(|path| {
                load_or_parse_source(
                    message_cache::CacheIdentity::for_client(ClientId::Codebuff),
                    path,
                    &source_cache,
                    pricing,
                    sessions::codebuff::parse_codebuff_file,
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    for outcome in codebuff_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // Freebuff shares Codebuff's ~/.config/manicode scan (same layout, same
    // directory — a separate product built on the same runtime). The two
    // parsers partition the shared file set under distinct cache identities:
    // codebuff emits chats with authoritative usage, freebuff emits estimated
    // rows for the rest.
    let freebuff_outcomes: Vec<CachedParseOutcome> = if include_freebuff {
        scan_result
            .get(ClientId::Codebuff)
            .par_iter()
            .map(|path| {
                load_or_parse_source(
                    message_cache::CacheIdentity::for_client(ClientId::Freebuff),
                    path,
                    &source_cache,
                    pricing,
                    sessions::freebuff::parse_freebuff_file,
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    for outcome in freebuff_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let droid_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Droid)
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Droid),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_droid_path_samples_only,
                sessions::droid::parse_droid_file,
            )
        })
        .collect();
    for outcome in droid_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // OpenClaw. Three sources, in this order:
    //
    // 1. Codex rollouts of the turns OpenClaw drove through Codex app-server:
    //    the ones in each agent's `codex-home` (found by the OpenClaw scan) and
    //    the ones the codex lane handed over from a shared user Codex home.
    //    They record every model response of a turn.
    // 2. The per-agent SQLite transcript stores, the live source.
    // 3. Legacy JSONL transcripts and published archives.
    //
    // A transcript that `openclaw doctor --fix` imported into SQLite keeps its
    // JSONL original on disk, so 2 and 3 dedup on the stable event-content
    // key (`openclaw:<event id>:<timestamp>:<input>:<output>`), first copy
    // wins. The SQLite fingerprint watches the `-wal` sidecar, so rows
    // committed only to the WAL still invalidate a cached entry.
    //
    // For a Codex turn the transcript only mirrors the final assistant message
    // with the *last* response's usage, so whenever a rollout read in (1)
    // recorded that turn, the mirror row (keyed
    // `openclaw:codex-mirror:<thread>:<turn>:…`) is dropped and the rollout's
    // messages are emitted under the OpenClaw session they were mirrored into.
    // The match is per turn (`RecordedCodexTurns`): a rollout stands in only
    // for the turns it holds. Without one the mirror row stays: a lower bound
    // beats nothing.
    {
        let openclaw_identity = message_cache::CacheIdentity::for_client(ClientId::OpenClaw);
        let mut openclaw_transcripts: Vec<&PathBuf> = Vec::new();
        let mut openclaw_codex_rollouts: Vec<&PathBuf> = Vec::new();
        for path in scan_result.get(ClientId::OpenClaw) {
            match sessions::openclaw::classify_openclaw_jsonl(path) {
                sessions::openclaw::OpenClawJsonlKind::Transcript => {
                    openclaw_transcripts.push(path)
                }
                sessions::openclaw::OpenClawJsonlKind::CodexRollout => {
                    openclaw_codex_rollouts.push(path)
                }
                sessions::openclaw::OpenClawJsonlKind::CodexHomeOther => {}
            }
        }

        let rollout_outcomes: Vec<(PathBuf, CodexSourceOutcome)> = openclaw_codex_rollouts
            .par_iter()
            .map(|path| {
                (
                    (*path).clone(),
                    load_or_parse_codex_source(path, &source_cache, pricing, &headless_roots),
                )
            })
            .collect();
        let mut rollout_messages = std::mem::take(&mut openclaw_owned_rollouts);
        for (path, (outcome, state)) in rollout_outcomes {
            let thread_from_name = sessions::codex::thread_id_from_rollout_path(&path);
            let mut recorded_thread: Option<String> = None;
            for mut message in outcome.messages {
                if message.client != sessions::codex::OPENCLAW_CLIENT_ID {
                    // The location says whose usage this is even when an older
                    // OpenClaw did not announce itself as the originator.
                    message.client = sessions::codex::OPENCLAW_CLIENT_ID.to_string();
                    if let Some(thread) = &thread_from_name {
                        message.session_id = thread.clone();
                    }
                }
                if recorded_thread.is_none() {
                    recorded_thread = Some(message.session_id.clone());
                }
                rollout_messages.push(message);
            }
            if let Some(thread) = recorded_thread {
                recorded_codex_turns.record(&thread, &state.turn_coverage);
            }
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            } else if outcome.invalidate_cache {
                source_cache.remove(
                    message_cache::CacheIdentity::for_client(ClientId::Codex),
                    &path,
                );
            }
        }

        let openclaw_db_outcomes: Vec<(PathBuf, CachedParseOutcome)> = scan_result
            .openclaw_dbs
            .par_iter()
            .map(|db_path| {
                (
                    db_path.clone(),
                    // A store whose read stopped partway hands back the prefix
                    // it got — reported for this scan, but not cacheable:
                    // cached, it would stand in for the store on every warm
                    // scan until the file happened to change.
                    load_or_parse_source_with_fingerprint_and_policy(
                        openclaw_identity,
                        db_path,
                        &source_cache,
                        pricing,
                        HistoryRetention::LiveFileOnly,
                        message_cache::SourceFingerprint::check_sqlite_path,
                        |path, _| {
                            let scan = sessions::openclaw::scan_openclaw_sqlite(path);
                            (scan.messages, scan.complete)
                        },
                    ),
                )
            })
            .collect();
        let openclaw_jsonl_outcomes: Vec<(PathBuf, CachedParseOutcome)> = openclaw_transcripts
            .par_iter()
            .map(|path| {
                (
                    (*path).clone(),
                    load_or_parse_source(
                        openclaw_identity,
                        path,
                        &source_cache,
                        pricing,
                        sessions::openclaw::parse_openclaw_transcript,
                    ),
                )
            })
            .collect();
        let mut openclaw_seen: HashSet<String> = HashSet::new();
        // Codex thread id -> the OpenClaw session that mirrored it.
        let mut mirrored_thread_sessions: HashMap<String, String> = HashMap::new();
        for (path, outcome) in openclaw_db_outcomes
            .into_iter()
            .chain(openclaw_jsonl_outcomes)
        {
            for message in outcome.messages {
                if let Some(mirror) = message
                    .dedup_key
                    .as_deref()
                    .and_then(sessions::openclaw::codex_mirror_turn_from_dedup_key)
                {
                    mirrored_thread_sessions
                        .entry(mirror.thread.to_string())
                        .or_insert_with(|| message.session_id.clone());
                    if recorded_codex_turns.covers(mirror.thread, mirror.turn) {
                        continue;
                    }
                }
                if should_keep_deduped_message(&mut openclaw_seen, &message) {
                    all_messages.push(message);
                }
            }
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            } else if outcome.invalidate_cache {
                source_cache.remove(openclaw_identity, &path);
            }
        }
        for mut message in rollout_messages {
            if let Some(session_id) = mirrored_thread_sessions.get(&message.session_id).cloned() {
                message.session_id = session_id;
            }
            if should_keep_deduped_message(&mut openclaw_seen, &message) {
                all_messages.push(message);
            }
        }
    }

    // Pi branch/fork copies prior assistant records into a new session file
    // (#1306). The parser stamps cross-session keys (entry id + timestamp
    // preferred, `responseId` only without an entry id, #122);
    // this lane drops the copies — first-wins in scan order, same key survives
    // warm cache hits.
    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Pi,
        sessions::pi::parse_pi_file,
    );

    let prime_agent_outcomes: Vec<(
        CachedParseOutcome,
        sessions::prime_agent::PrimeFileAccounting,
    )> = scan_result
        .get(ClientId::PrimeAgent)
        .par_iter()
        .map(|path| load_or_parse_prime_source(path, &source_cache, pricing))
        .collect();
    let mut prime_agent_messages = Vec::new();
    let mut prime_agent_accounting = Vec::new();
    for (outcome, accounting) in prime_agent_outcomes {
        prime_agent_accounting.push(accounting);
        prime_agent_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }
    let mut prime_agent_messages = sessions::prime_agent::reconcile_prime_agent_messages(
        prime_agent_messages,
        &prime_agent_accounting,
    );
    apply_pricing_to_messages(&mut prime_agent_messages, pricing);
    all_messages.extend(prime_agent_messages);
    flush_lane(&mut all_messages, &flush_context, sink);

    let kimchi_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Kimchi)
        .par_iter()
        .map(|path| {
            load_or_parse_source(
                message_cache::CacheIdentity::for_client(ClientId::Kimchi),
                path,
                &source_cache,
                pricing,
                sessions::kimchi::parse_kimchi_file,
            )
        })
        .collect();
    let mut kimchi_seen: HashSet<String> = HashSet::new();
    for outcome in kimchi_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut kimchi_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let reasonix_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Reasonix)
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Reasonix),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_reasonix_path_samples_only,
                sessions::reasonix::parse_reasonix_file,
            )
        })
        .collect();
    for outcome in reasonix_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // Senpi and Omp share the Pi record format and its fork-copy behavior
    // (#1306); dedup the same way as the Pi lane.
    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Senpi,
        sessions::senpi::parse_senpi_file,
    );

    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Omp,
        sessions::omp::parse_omp_file,
    );

    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::CraftAgent,
        sessions::craft_agent::parse_craft_agent_file,
    );

    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Kwwk,
        sessions::kwwk::parse_kwwk_file,
    );

    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::TraeCli,
        sessions::trae_cli::parse_trae_cli_file,
    );

    let augment_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Augment)
        .par_iter()
        .map(|path| {
            load_or_parse_source(
                message_cache::CacheIdentity::for_client(ClientId::Augment),
                path,
                &source_cache,
                pricing,
                sessions::augment::parse_augment_file,
            )
        })
        .collect();
    let mut augment_seen: HashSet<String> = HashSet::new();
    for outcome in augment_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut augment_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // Command Code's v3 transcripts persist per-request usage and cost
    // (`usage` with `inputTokens`/`outputTokens`/`cacheReadTokens`/
    // `cacheWriteTokens`/`costUsd`) on assistant lines, so the parser embeds
    // provider-reported cost when present. Reprice only messages that carry no
    // embedded cost, mirroring the gjc/junie lanes' guards. The model id comes
    // from the transcript's own `model`/`model_change` records (canonicalized,
    // e.g. "MiniMaxAI/MiniMax-M3-Free" -> "MiniMax-M3-Free"), falling back to
    // ~/.commandcode/config.json, so the source cache — which fingerprints only
    // the transcript file — is bypassed: otherwise a model change would leave
    // stale cached pricing until the transcript itself changed. Message-level
    // dedup collapses `/fork`/`/clone` copies of the same entries across files.
    let mut commandcode_seen: HashSet<String> = HashSet::new();
    let commandcode_messages: Vec<UnifiedMessage> = scan_result
        .get(ClientId::CommandCode)
        .par_iter()
        .flat_map(|path| {
            sessions::commandcode::parse_commandcode_file(path)
                .into_iter()
                .map(|mut msg| {
                    if msg.cost <= 0.0 {
                        apply_pricing_if_available(&mut msg, pricing);
                    }
                    msg
                })
                .collect::<Vec<_>>()
        })
        .collect();
    all_messages.extend(
        commandcode_messages
            .into_iter()
            .filter(|message| should_keep_deduped_message(&mut commandcode_seen, message)),
    );

    // gjc (gajae-code) JSONL sessions. Binding note N1: this cached cluster
    // MUST obtain messages via the non-repricing parser and apply the A1
    // Hermes guard explicitly (reprice only when the embedded usage.cost.total
    // was absent, i.e. cost <= 0.0). Routing through load_or_parse_source /
    // apply_pricing_to_messages / cached_messages would reprice unconditionally
    // and overwrite gjc's authoritative embedded cost, silently downgrading to
    // A2 on the dominant cached path. Message-level dedup via
    // should_keep_deduped_message collapses depth-1/depth-2 replays.
    let mut gjc_seen: HashSet<String> = HashSet::new();
    let gjc_messages: Vec<UnifiedMessage> = scan_result
        .get(ClientId::Gjc)
        .par_iter()
        .flat_map(|path| {
            sessions::gjc::parse_gjc_file(path)
                .into_iter()
                .map(|mut msg| {
                    if msg.cost <= 0.0 {
                        apply_pricing_if_available(&mut msg, pricing);
                    }
                    msg
                })
                .collect::<Vec<_>>()
        })
        .collect();
    all_messages.extend(
        gjc_messages
            .into_iter()
            .filter(|message| should_keep_deduped_message(&mut gjc_seen, message)),
    );

    // Junie events carry authoritative per-call `modelUsage.cost` values.
    // Keep this off the generic source cache because cached_messages()
    // reprices every message unconditionally; only fill cost from pricing
    // when Junie emitted no usable cost.
    let mut junie_seen: HashSet<String> = HashSet::new();
    let junie_messages: Vec<UnifiedMessage> = scan_result
        .get(ClientId::Junie)
        .par_iter()
        .flat_map(|path| {
            sessions::junie::parse_junie_file(path)
                .into_iter()
                .map(|mut msg| {
                    if msg.cost <= 0.0 {
                        apply_pricing_if_available(&mut msg, pricing);
                    }
                    msg
                })
                .collect::<Vec<_>>()
        })
        .collect();
    all_messages.extend(
        junie_messages
            .into_iter()
            .filter(|message| should_keep_deduped_message(&mut junie_seen, message)),
    );

    // ZCode v2 CLI stores authoritative model usage in SQLite.
    if let Some(db_path) = &scan_result.zcode_db {
        let CachedParseOutcome {
            messages,
            cache_entry,
            ..
        } = load_or_parse_sqlite_source(
            message_cache::CacheIdentity::for_client(ClientId::Zcode),
            db_path,
            &source_cache,
            pricing,
            sessions::zcode::parse_zcode_sqlite,
        );
        all_messages.extend(messages);
        if let Some(entry) = cache_entry {
            source_cache.insert(entry);
        }
    }

    // Cherry Studio (Electron desktop) writes standard Claude Code transcripts
    // under its app-data `.claude/projects`; parse them with the shared
    // claudecode logic re-tagged as `cherrystudio`.
    let cherrystudio_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::CherryStudio)
        .par_iter()
        .map(|path| {
            load_or_parse_source(
                message_cache::CacheIdentity::for_client(ClientId::CherryStudio),
                path,
                &source_cache,
                pricing,
                sessions::cherrystudio::parse_cherrystudio_file,
            )
        })
        .collect();
    for outcome in cherrystudio_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // DeepSeek Harness (DSH) zstd JSONL transcripts. Every `assistant/message`
    // carries authoritative usage but never a cost, so pricing is the only cost
    // source — the generic source cache (which reprices unconditionally) is
    // safe here, same as opencodereview. Forking copies the parent's completed
    // prefix into the child transcript verbatim, so the lane also needs one
    // cross-file dedup pass on the per-call `message.id`.
    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Dsh,
        sessions::dsh::parse_dsh_file,
    );

    // Mizar append-only JSONL transcripts. Each `assistant` entry carries
    // authoritative per-call usage with no embedded monetary cost, and forks
    // copy the parent prefix verbatim up to `forkSeq` (inclusive), so one
    // cross-file dedup pass backs up the `forkSeq` boundary.
    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Mizar,
        sessions::mizar::parse_mizar_file,
    );

    // Freehand (microsoft/FreeHand) session directories
    // (`~/.freehand/sessions/<id>/session.json`). The parse also reads the
    // session's `config.json`, `.state/meta.json`, and the sibling per-call
    // trace under `trace/<id>/`, so the fingerprint watches all of them: a
    // trace-only append (the usual case after a model call) must invalidate
    // the cached parse even though `session.json` itself never changes.
    let freehand_paths = scan_result.get(ClientId::Freehand);
    let freehand_outcomes: Vec<CachedParseOutcome> = freehand_paths
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Freehand),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_freehand_path_samples_only,
                sessions::freehand::parse_freehand_session,
            )
        })
        .collect();
    for outcome in freehand_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // Vibe's metadata is stable while journals grow and generations rotate.
    let vibe_outcomes: Vec<_> = scan_result
        .get(ClientId::Vibe)
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Vibe),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_vibe_path_samples_only,
                sessions::vibe::parse_vibe_session,
            )
        })
        .collect();
    for outcome in vibe_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    parse_cached_lane(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Raven,
        sessions::raven::parse_raven_file,
    );

    // LM Studio local-server logs can retain or repeat the same final response
    // across files. Response IDs provide a stable cross-file dedup key, while
    // the parser marks local inference as an authoritative zero-dollar cost so
    // the generic cache cannot apply cloud model pricing.
    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::LmStudio,
        sessions::lmstudio::parse_lmstudio_file,
    );

    // Unsloth Studio stores both internal chat usage and authenticated API
    // receipts in a live SQLite database. Use the SQLite-aware fingerprint so
    // WAL-only writes invalidate the cache, then dedupe configured overlapping
    // roots by the stable message/request identities emitted by the parser.
    let unsloth_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Unsloth)
        .par_iter()
        .map(|db_path| {
            load_or_parse_sqlite_source(
                message_cache::CacheIdentity::for_client(ClientId::Unsloth),
                db_path,
                &source_cache,
                pricing,
                sessions::unsloth::parse_unsloth_sqlite,
            )
        })
        .collect();
    let mut unsloth_seen = HashSet::new();
    for outcome in unsloth_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut unsloth_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // Hindsight persists exact LLM usage metadata from its self-hosted memory
    // service. The client integration parses a local append-only JSONL mirror
    // synchronized by `tokens hindsight sync`. Request IDs provide a stable
    // cross-file dedup key.
    parse_cached_lane_deduped(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Hindsight,
        sessions::hindsight::parse_hindsight_file,
    );

    // ZCode (Z.ai GLM-5.2 ADE) JSONL sessions. Token usage may be embedded
    // from the API response; otherwise estimated from content.
    let zcode_messages: Vec<UnifiedMessage> = scan_result
        .get(ClientId::Zcode)
        .par_iter()
        .flat_map(|path| {
            sessions::zcode::parse_zcode_file(path)
                .into_iter()
                .map(|mut msg| {
                    apply_pricing_if_available(&mut msg, pricing);
                    msg
                })
                .collect::<Vec<_>>()
        })
        .collect();
    all_messages.extend(zcode_messages);

    // opencodereview `llm_response` records carry usage but never a cost, so
    // every message leaves the parser at 0.0 and pricing is its only cost
    // source. That makes the generic source cache safe here — unlike Junie
    // above, there is no authoritative embedded cost for cached_messages()'s
    // unconditional reprice to overwrite. The parser also dedups within a file
    // on its own, so no cross-file `should_keep_deduped_message` pass is needed.
    parse_cached_lane(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::OpenCodeReview,
        sessions::opencodereview::parse_opencodereview_file,
    );

    let kimi_paths = scan_result.get(ClientId::Kimi);
    let kimi_outcomes: Vec<CachedParseOutcome> = kimi_paths
        .par_iter()
        .map(|path| {
            let parse: fn(&Path) -> Vec<UnifiedMessage> = if sessions::kimi::is_kimi_code_path(path)
            {
                sessions::kimi::parse_kimi_code_file
            } else {
                sessions::kimi::parse_kimi_file
            };
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Kimi),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_kimi_path_samples_only,
                parse,
            )
        })
        .collect();
    // Keep each path paired with its messages so the workspace lookup can key
    // on the kimi-code root: workspaces.json/session_index.jsonl are shared by
    // every session under one root, so they are resolved here instead of being
    // fingerprinted — watching them would let one new workspace invalidate
    // every other session's cache entry.
    let mut kimi_lane: Vec<(PathBuf, Vec<UnifiedMessage>)> =
        Vec::with_capacity(kimi_outcomes.len());
    for (path, outcome) in kimi_paths.iter().zip(kimi_outcomes) {
        kimi_lane.push((path.clone(), outcome.messages));
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }
    sessions::kimi::apply_code_workspaces(&mut kimi_lane);
    for (_, messages) in kimi_lane {
        all_messages.extend(messages);
    }

    // Parse Qwen files
    parse_cached_lane(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Qwen,
        sessions::qwen::parse_qwen_file,
    );

    // Qoder and Qoder CN. One client lane fed by three local sources:
    //
    // - CLI transcripts under `<config>/projects/` (both editions, the China
    //   root is added by the scanner as an extra scan path),
    // - structured segment logs under `<config>/logs/sessions/**/segments/`,
    //   which are the only record of `--no-session-persistence` calls,
    // - the desktop IDE's `chat_message` SQLite store, whose `token_info`
    //   survives even when the embedded agent reports zeroed token columns.
    //
    // The three sources overlap: a persisted session's request appears both in
    // its transcript and in a segment log. Every per-request record is keyed on
    // Qoder's own `request_id`, and `collapse_qoder_messages` keeps one row per
    // key, so the scan order of the sources and of the files inside them cannot
    // change the total. Rows whose usage Qoder zeroed (managed-model credits)
    // never reach this lane: they carry no measurable tokens, and the parser
    // does not estimate them.
    {
        let qoder_identity = message_cache::CacheIdentity::for_client(ClientId::Qoder);
        let qoder_outcomes: Vec<CachedParseOutcome> = scan_result
            .get(ClientId::Qoder)
            .par_iter()
            .map(|path| {
                let parse: fn(&Path) -> Vec<UnifiedMessage> =
                    if sessions::qoder::is_qoder_segment_path(path) {
                        sessions::qoder::parse_qoder_segment_file
                    } else {
                        sessions::qoder::parse_qoder_transcript_file
                    };
                load_or_parse_source(qoder_identity, path, &source_cache, pricing, parse)
            })
            .collect();

        // A store whose read stopped partway hands back the prefix it got —
        // reported for this scan, but not cacheable: cached, it would stand in
        // for the whole table until the database happened to change.
        let qoder_ide_outcomes: Vec<CachedParseOutcome> = scan_result
            .qoder_ide_dbs
            .par_iter()
            .map(|db_path| {
                load_or_parse_source_with_fingerprint_and_policy(
                    qoder_identity,
                    db_path,
                    &source_cache,
                    pricing,
                    HistoryRetention::LiveFileOnly,
                    message_cache::SourceFingerprint::check_sqlite_path,
                    |path, _| {
                        let scan = sessions::qoder::scan_qoder_ide_db(path);
                        (scan.messages, scan.complete)
                    },
                )
            })
            .collect();

        let mut qoder_lane: Vec<UnifiedMessage> = Vec::new();
        for outcome in qoder_outcomes.into_iter().chain(qoder_ide_outcomes) {
            qoder_lane.extend(outcome.messages);
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            }
        }
        all_messages.extend(sessions::qoder::collapse_qoder_messages(qoder_lane));
    }

    let roocode_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::RooCode)
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::RooCode),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_roo_path_samples_only,
                sessions::roocode::parse_roocode_file,
            )
        })
        .collect();
    for outcome in roocode_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let kilocode_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::KiloCode)
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::KiloCode),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_roo_path_samples_only,
                sessions::kilocode::parse_kilocode_file,
            )
        })
        .collect();
    for outcome in kilocode_outcomes {
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let cline_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Cline)
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Cline),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_cline_path_samples_only,
                sessions::cline::parse_cline_file,
            )
        })
        .collect();
    let mut cline_seen: HashSet<String> = HashSet::new();
    for outcome in cline_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut cline_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    parse_cached_lane(
        &scan_result,
        &mut source_cache,
        pricing,
        &mut all_messages,
        ClientId::Mux,
        sessions::mux::parse_mux_file,
    );

    // fx (vercel-labs/fx) per-session usage snapshots
    // (`~/.fx/sessions/<id>/usage-v2.json`). The parse also reads the sibling
    // `session.json`, so the fingerprint watches it: it carries the workspace
    // root and the authoritative timestamps, and a cached parse that ignored it
    // could keep a session on the wrong day. Titles come from the shared
    // `sessions/index.json` and are applied below instead of being fingerprinted
    // — one index backs every session, so watching it would make each new
    // session invalidate all the others. Each path stays paired with the
    // messages it produced so the title lookup can key on the sessions
    // directory too: fx session ids only have to be unique within one tree, and
    // a second configured scan root can repeat one.
    let fx_paths = scan_result.get(ClientId::Fx);
    let fx_outcomes: Vec<CachedParseOutcome> = fx_paths
        .par_iter()
        .map(|path| {
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Fx),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_fx_path_samples_only,
                sessions::fx::parse_fx_file,
            )
        })
        .collect();
    let mut fx_lane: Vec<(PathBuf, Vec<UnifiedMessage>)> = Vec::with_capacity(fx_outcomes.len());
    for (path, outcome) in fx_paths.iter().zip(fx_outcomes) {
        fx_lane.push((path.clone(), outcome.messages));
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }
    sessions::fx::apply_session_titles(&mut fx_lane);
    for (_, messages) in fx_lane {
        all_messages.extend(messages);
    }

    // Kilo CLI: SQLite database
    if let Some(db_path) = &scan_result.kilo_db {
        let kilo_messages: Vec<UnifiedMessage> = sessions::kilo::parse_kilo_sqlite(db_path)
            .into_iter()
            .map(|mut msg| {
                apply_pricing_if_available(&mut msg, pricing);
                msg
            })
            .collect();
        all_messages.extend(kilo_messages);
    }

    // Rows shared by several Hermes databases are deduped inside the parser.
    all_messages.extend(parse_hermes_databases_with_pricing(
        &scan_result.hermes_db_paths(),
        pricing,
    ));

    if let Some(db_path) = &scan_result.goose_db {
        let goose_messages: Vec<UnifiedMessage> = sessions::goose::parse_goose_sqlite(db_path)
            .into_iter()
            .map(|mut msg| {
                apply_pricing_if_available(&mut msg, pricing);
                msg
            })
            .collect();
        all_messages.extend(goose_messages);
    }

    // Devin CLI stores authoritative model usage in SQLite. Multiple paths can
    // be configured through scanner extra roots, so parse and dedupe all of
    // them instead of silently ignoring non-default databases.
    let mut devin_cli_session_ids: HashSet<String> = HashSet::new();
    if include_devin_cli || include_devin_cloud {
        let devin_cli_outcomes: Vec<CachedParseOutcome> = scan_result
            .devin_dbs
            .par_iter()
            .map(|db_path| {
                load_or_parse_sqlite_source(
                    message_cache::CacheIdentity::for_client(ClientId::DevinCli),
                    db_path,
                    &source_cache,
                    pricing,
                    sessions::devin::parse_devin_cli_sqlite,
                )
            })
            .collect();
        let mut devin_cli_seen = HashSet::new();
        for outcome in devin_cli_outcomes {
            for message in outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut devin_cli_seen, message))
            {
                devin_cli_session_ids.insert(message.session_id.clone());
                if include_devin_cli {
                    all_messages.push(message);
                }
            }
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            }
        }
    }

    for db_path in scan_result.zed_db_paths() {
        let outcome = load_or_parse_sqlite_source(
            message_cache::CacheIdentity::for_client(ClientId::Zed),
            &db_path,
            &source_cache,
            pricing,
            sessions::zed::parse_zed_sqlite,
        );
        all_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let mut ada_seen = HashSet::new();
    for db_path in scan_result.get(ClientId::Ada) {
        let outcome = load_or_parse_sqlite_source(
            message_cache::CacheIdentity::for_client(ClientId::Ada),
            db_path,
            &source_cache,
            pricing,
            sessions::ada::parse_ada_sqlite,
        );
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut ada_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let mut alma_seen = HashSet::new();
    for db_path in scan_result.alma_db_paths() {
        let outcome = load_or_parse_sqlite_source(
            message_cache::CacheIdentity::for_client(ClientId::Alma),
            &db_path,
            &source_cache,
            pricing,
            sessions::alma::parse_alma_sqlite,
        );
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut alma_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let kiro_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::Kiro)
        .par_iter()
        .map(|path| {
            // Kiro-aware fingerprint: IDE `sess_*/session.json` sources derive
            // their token counts from the sibling `messages.jsonl`, so that
            // file must participate in the cache key or an append landing
            // after the last `session.json` write is ignored forever.
            load_or_parse_source_with_fingerprint(
                message_cache::CacheIdentity::for_client(ClientId::Kiro),
                path,
                &source_cache,
                pricing,
                message_cache::SourceFingerprint::check_kiro_path_samples_only,
                sessions::kiro::parse_kiro_file,
            )
        })
        .collect();
    // Collect Kiro file messages before extending so snapshot suppression can
    // see execution coverage across files (it is a cross-file merge concern,
    // like merge_workbuddy_messages, and must run after cache loads).
    let mut kiro_file_messages: Vec<UnifiedMessage> = Vec::new();
    for outcome in kiro_outcomes {
        kiro_file_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }
    all_messages.extend(sessions::kiro::suppress_snapshots_covered_by_executions(
        kiro_file_messages,
    ));

    if let Some(db_path) = &scan_result.kiro_db {
        let kiro_db_messages: Vec<UnifiedMessage> = sessions::kiro::parse_kiro_sqlite(db_path)
            .into_iter()
            .map(|mut msg| {
                apply_pricing_if_available(&mut msg, pricing);
                msg
            })
            .collect();
        all_messages.extend(kiro_db_messages);
    }

    // Crush decides its day split at parse time (it allocates session cost
    // across days), so it needs the pinned zone here — the post-parse
    // `rebucket_days` pass cannot recover a split this grouping collapsed.
    let crush_bucket_timezone = bucket_tz::BucketTimezone::from_scanner_settings(scanner_settings);
    for source in &scan_result.crush_dbs {
        let crush_messages: Vec<UnifiedMessage> =
            sessions::crush::parse_crush_sqlite_in(&source.db_path, &crush_bucket_timezone)
                .into_iter()
                .map(|mut msg| {
                    msg.set_workspace(source.workspace_key.clone(), source.workspace_label.clone());
                    apply_pricing_if_available(&mut msg, pricing);
                    msg
                })
                .collect();
        all_messages.extend(crush_messages);
    }

    // Sync-cache JSONL and on-disk conversation databases are merged (and
    // de-duplicated per session) by `merge_antigravity_sources`. Only the
    // databases go through the source cache: they are what a desktop install
    // accumulates (often gigabytes), and without the cache every scan reopened
    // and decoded all of them.
    let (antigravity_db_paths, antigravity_sync_paths) =
        sessions::antigravity::partition_antigravity_sources(
            scan_result.get(ClientId::Antigravity),
        );
    let antigravity_db_outcomes: Vec<CachedParseOutcome> = antigravity_db_paths
        .par_iter()
        .map(|path| {
            load_or_parse_sqlite_source(
                message_cache::CacheIdentity::for_client(ClientId::Antigravity),
                path,
                &source_cache,
                pricing,
                sessions::antigravity::parse_antigravity_db,
            )
        })
        .collect();
    let mut antigravity_db_messages = Vec::new();
    for outcome in antigravity_db_outcomes {
        antigravity_db_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }
    let antigravity_sync_messages: Vec<UnifiedMessage> = antigravity_sync_paths
        .par_iter()
        .flat_map(|path| sessions::antigravity::parse_antigravity_file(path))
        .map(|mut msg| {
            apply_pricing_if_available(&mut msg, pricing);
            msg
        })
        .collect();
    all_messages.extend(sessions::antigravity::merge_antigravity_sources(
        antigravity_db_messages,
        antigravity_sync_messages,
    ));

    let antigravity_cli_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::AntigravityCli)
        .par_iter()
        .map(|path| {
            load_or_parse_sqlite_source(
                message_cache::CacheIdentity::for_client(ClientId::AntigravityCli),
                path,
                &source_cache,
                pricing,
                sessions::antigravity_cli::parse_antigravity_cli_file,
            )
        })
        .collect();
    // Forks copy earlier responses into a new database. Keep each cache entry complete.
    let mut antigravity_cli_seen = HashSet::new();
    for outcome in antigravity_cli_outcomes {
        all_messages.extend(
            outcome
                .messages
                .into_iter()
                .filter(|message| should_keep_deduped_message(&mut antigravity_cli_seen, message)),
        );
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    // Trae API dump uses exact dollar_float totals, so pricing lookup is not needed.
    let trae_messages: Vec<UnifiedMessage> = scan_result
        .get(ClientId::Trae)
        .par_iter()
        .flat_map(|path| sessions::trae::parse_trae_file("trae", path))
        .collect();
    let deduped_trae_messages = dedupe_latest_trae_messages(trae_messages);
    all_messages.extend(deduped_trae_messages);

    let codebuddy_outcomes: Vec<CachedParseOutcome> = scan_result
        .get(ClientId::CodeBuddy)
        .par_iter()
        .map(|path| {
            load_or_parse_source(
                message_cache::CacheIdentity::for_client(ClientId::CodeBuddy),
                path,
                &source_cache,
                pricing,
                sessions::codebuddy::parse_codebuddy_file,
            )
        })
        .collect();
    let mut codebuddy_seen: HashSet<String> = HashSet::new();
    for outcome in codebuddy_outcomes {
        all_messages.extend(outcome.messages.into_iter().filter(|message| {
            message
                .dedup_key
                .as_ref()
                .is_none_or(|key| codebuddy_seen.insert(key.clone()))
        }));
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }

    let mut devin_local_session_ids = devin_cli_session_ids.clone();

    // Devin Desktop ACP file names are unrelated to the CLI database session
    // ids. Resolve their session titles through the database so the CLI can
    // take precedence only when both sources really describe one session.
    if include_devin_desktop || include_devin_cloud {
        // Lookups are constructed only for cache misses. Key them by the
        // post-validation database snapshot so parallel misses that observe
        // different SQLite states never share stale metadata; identical
        // snapshots still share one query on a cold scan.
        let devin_desktop_lookups = DevinDesktopLookupCache::default();
        let devin_desktop_outcomes: Vec<CachedParseOutcome> = scan_result
            .get(ClientId::DevinDesktop)
            .par_iter()
            .map(|path| {
                load_or_parse_source_with_fingerprint_context(
                    message_cache::CacheIdentity::for_client(ClientId::DevinDesktop),
                    path,
                    &source_cache,
                    pricing,
                    |path, cached| {
                        message_cache::SourceFingerprint::check_devin_desktop_path_samples_only(
                            path,
                            &scan_result.devin_dbs,
                            cached,
                        )
                    },
                    |path, fingerprint| {
                        if let Some(fingerprint) = fingerprint {
                            let lookup_cell = devin_desktop_lookup_cell_for_snapshot(
                                &devin_desktop_lookups,
                                &scan_result.devin_dbs,
                                fingerprint,
                            );
                            let lookup = lookup_cell.get_or_init(|| {
                                sessions::devin::load_devin_desktop_session_lookup(
                                    &scan_result.devin_dbs,
                                )
                            });
                            sessions::devin::parse_devin_desktop_ndjson_with_lookup(path, lookup)
                        } else {
                            // Unreadable sources cannot produce a cache entry,
                            // so they do not need a snapshot-keyed lookup.
                            sessions::devin::parse_devin_desktop_ndjson_with_lookup(
                                path,
                                &sessions::devin::load_devin_desktop_session_lookup(
                                    &scan_result.devin_dbs,
                                ),
                            )
                        }
                    },
                )
            })
            .collect();
        for outcome in devin_desktop_outcomes {
            for message in outcome.messages {
                let session_id = message.session_id.clone();
                let cli_already_has_session = devin_cli_session_ids.contains(&session_id);
                devin_local_session_ids.insert(session_id);
                if include_devin_desktop && !cli_already_has_session {
                    all_messages.push(message);
                }
            }
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            }
        }
    }

    // Devin Cloud reports the same sessions as the local Devin products when
    // they are connected to one account. Local records are exact per-response
    // usage, so they win; cloud rows remain only for sessions no local source
    // recorded. Rows carrying only ACU/credits never parse into token messages.
    if include_devin_cloud {
        let devin_cloud_outcomes: Vec<CachedParseOutcome> = scan_result
            .get(ClientId::DevinCloud)
            .par_iter()
            .map(|path| {
                load_or_parse_source(
                    message_cache::CacheIdentity::for_client(ClientId::DevinCloud),
                    path,
                    &source_cache,
                    pricing,
                    sessions::devin_cloud::parse_devin_cloud_file,
                )
            })
            .collect();
        let mut devin_cloud_seen = HashSet::new();
        for outcome in devin_cloud_outcomes {
            all_messages.extend(
                outcome
                    .messages
                    .into_iter()
                    .filter(|message| !devin_local_session_ids.contains(&message.session_id))
                    .filter(|message| should_keep_deduped_message(&mut devin_cloud_seen, message)),
            );
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            }
        }
    }

    let (workbuddy_detailed_paths, workbuddy_fallback_paths) =
        partition_workbuddy_paths(scan_result.get(ClientId::WorkBuddy));
    let workbuddy_detailed_outcomes: Vec<CachedParseOutcome> = workbuddy_detailed_paths
        .par_iter()
        .map(|path| {
            load_or_parse_source(
                message_cache::CacheIdentity::for_client(ClientId::WorkBuddy),
                path,
                &source_cache,
                pricing,
                sessions::workbuddy::parse_workbuddy_file,
            )
        })
        .collect();
    let workbuddy_fallback_outcomes: Vec<CachedParseOutcome> = workbuddy_fallback_paths
        .par_iter()
        .map(|path| {
            load_or_parse_sqlite_source(
                message_cache::CacheIdentity::for_client(ClientId::WorkBuddy),
                path,
                &source_cache,
                pricing,
                sessions::workbuddy::parse_workbuddy_file,
            )
        })
        .collect();
    let mut workbuddy_detailed_messages = Vec::new();
    for outcome in workbuddy_detailed_outcomes {
        workbuddy_detailed_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }
    let mut workbuddy_fallback_messages = Vec::new();
    for outcome in workbuddy_fallback_outcomes {
        workbuddy_fallback_messages.extend(outcome.messages);
        if let Some(entry) = outcome.cache_entry {
            source_cache.insert(entry);
        }
    }
    all_messages.extend(merge_workbuddy_messages(
        workbuddy_detailed_messages,
        workbuddy_fallback_messages,
    ));

    for db in scan_result.get(ClientId::RaycastAgents) {
        let mut messages = sessions::raycast_agents::parse(db);
        apply_pricing_to_messages(&mut messages, pricing);
        all_messages.extend(messages);
    }

    if include_all || flush_context.requested.contains(ClientId::Artex.as_str()) {
        let mut artex_messages = sessions::artex::scan(use_env_roots);
        apply_pricing_to_messages(&mut artex_messages, pricing);
        all_messages.extend(artex_messages);
    }

    if include_all || flush_context.requested.contains(ClientId::NewApi.as_str()) {
        let mut new_api_messages = sessions::new_api::scan(use_env_roots);
        apply_pricing_to_messages(&mut new_api_messages, pricing);
        all_messages.extend(new_api_messages);
    }

    if include_synthetic {
        if let Some(db_path) = &scan_result.synthetic_db {
            let outcome = load_or_parse_sqlite_source(
                message_cache::CacheIdentity::synthetic(),
                db_path,
                &source_cache,
                pricing,
                sessions::synthetic::parse_octofriend_sqlite,
            );
            all_messages.extend(outcome.messages);
            if let Some(entry) = outcome.cache_entry {
                source_cache.insert(entry);
            }
        }
    }

    if cache_policy == SourceCachePolicy::Persistent {
        source_cache.save_if_dirty();
    }

    // retain/normalize/rebucket used to run here as three whole-set passes.
    // They now run per message inside `flush_lane`, which is also where the
    // messages are released.
    flush_lane(&mut all_messages, &flush_context, sink);
}

fn dedupe_latest_trae_messages(mut messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    let mut latest_by_session: HashMap<String, UnifiedMessage> = HashMap::new();

    for message in messages.drain(..) {
        let session_id = message.session_id.clone();
        match latest_by_session.get_mut(&session_id) {
            Some(existing) => {
                let should_replace = message.timestamp > existing.timestamp
                    || (message.timestamp == existing.timestamp
                        && message.dedup_key.as_ref().is_some_and(|key| {
                            existing
                                .dedup_key
                                .as_ref()
                                .is_none_or(|existing_key| key > existing_key)
                        }));
                if should_replace {
                    *existing = message;
                }
            }
            None => {
                let _ = latest_by_session.insert(session_id, message);
            }
        }
    }

    let mut deduped: Vec<UnifiedMessage> = latest_by_session.into_values().collect();
    deduped.sort_unstable_by(|a, b| {
        a.session_id
            .cmp(&b.session_id)
            .then_with(|| a.timestamp.cmp(&b.timestamp))
    });
    deduped
}

fn partition_workbuddy_paths(paths: &[PathBuf]) -> (Vec<&PathBuf>, Vec<&PathBuf>) {
    paths
        .iter()
        .partition(|path| sessions::workbuddy::is_detailed_workbuddy_source(path))
}

/// Find the root and shorten the path for later lookups.
fn disjoint_set_root(parents: &mut [usize], node: usize) -> usize {
    let mut root = node;
    while parents[root] != root {
        root = parents[root];
    }
    let mut walk = node;
    while parents[walk] != root {
        let next = parents[walk];
        parents[walk] = root;
        walk = next;
    }
    root
}

fn merge_workbuddy_messages(
    detailed_messages: Vec<UnifiedMessage>,
    fallback_messages: Vec<UnifiedMessage>,
) -> Vec<UnifiedMessage> {
    // The SQLite fallback carries ONE cumulative row per session (dated solely by
    // `updated_at`), while the detailed JSONL carries accurate per-message rows.
    // A fallback row is redundant exactly when its session already has detailed
    // coverage — independent of which calendar day `updated_at` lands on. Keying
    // this on the session (not the date) fixes two failures of the old
    // date-overlap check: it no longer double-counts a session whose aggregate
    // lands on a day with no detailed rows, and no longer drops a fallback-only
    // session that merely shares a day with unrelated detailed activity. Both
    // parsers derive `session_id` from the same WorkBuddy session identifier, so
    // the keys are directly comparable.
    let detailed_sessions: HashSet<String> = detailed_messages
        .iter()
        .filter(|message| !message.session_id.is_empty())
        .map(|message| message.session_id.clone())
        .collect();
    // Group by session key and every copy key. The largest row represents
    // the group, with scan order breaking ties.
    let mut parents: Vec<_> = (0..detailed_messages.len()).collect();
    let mut sessions = HashMap::new();
    let mut copies = HashMap::new();
    let completeness = |index: usize| {
        (
            detailed_messages[index].tokens.total(),
            std::cmp::Reverse(index),
        )
    };
    for (index, message) in detailed_messages.iter().enumerate() {
        let Some(key) = message.dedup_key.as_deref() else {
            continue;
        };
        let (session_key, copy_keys) = sessions::tencent_buddy::split_workbuddy_dedup_key(key);
        let by_session = *sessions.entry(session_key).or_insert(index);
        let by_copy = copy_keys
            .lines()
            .map(|key| *copies.entry(key).or_insert(index));
        for previous in std::iter::once(by_session).chain(by_copy) {
            let left = disjoint_set_root(&mut parents, previous);
            let right = disjoint_set_root(&mut parents, index);
            if completeness(left) >= completeness(right) {
                parents[right] = left;
            } else {
                parents[left] = right;
            }
        }
    }
    let mut merged: Vec<_> = detailed_messages
        .into_iter()
        .enumerate()
        .filter_map(|(index, message)| (parents[index] == index).then_some(message))
        .collect();

    let mut seen = HashSet::new();
    merged.extend(fallback_messages.into_iter().filter(|message| {
        !detailed_sessions.contains(&message.session_id)
            && should_keep_deduped_message(&mut seen, message)
    }));
    merged
}

fn filter_unified_messages(
    messages: Vec<UnifiedMessage>,
    options: &LocalParseOptions,
) -> Vec<UnifiedMessage> {
    let mut filtered = messages;

    if let Some(year) = &options.year {
        let year_prefix = format!("{}-", year);
        filtered.retain(|m| m.date.starts_with(&year_prefix));
    }

    if let Some(since) = &options.since {
        filtered.retain(|m| m.date.as_str() >= since.as_str());
    }

    if let Some(until) = &options.until {
        filtered.retain(|m| m.date.as_str() <= until.as_str());
    }

    filtered
}

#[derive(Clone, Copy)]
enum GraphPricingRequirement {
    Lenient,
    Submission,
}

async fn generate_graph_with_loaded_pricing(
    options: ReportOptions,
    pricing: Option<&pricing::PricingService>,
    pricing_requirement: GraphPricingRequirement,
) -> Result<GraphResult, String> {
    let start = Instant::now();

    let home_dir = get_home_dir_string(&options.home_dir)?;

    let clients: Vec<String> = options.clients.clone().unwrap_or_else(|| {
        let mut clients: Vec<String> = ClientId::ALL
            .iter()
            .map(|c| c.as_str().to_string())
            .collect();
        clients.push("synthetic".to_string());
        clients
    });

    let bucket_timezone =
        bucket_tz::BucketTimezone::from_scanner_settings(&options.scanner_settings);

    // Fold straight out of the parse. Collecting here and filtering afterwards
    // is what made this path hold every message at once (#1209); the sink
    // applies the same date filters per message and drops each one after it
    // has landed in the day map and produced its session span.
    let mut sink = GraphSink::new(Some(&options), pricing, pricing_requirement);
    parse_all_messages_streaming_with_env_strategy(
        &home_dir,
        &clients,
        pricing,
        options.use_env_roots,
        &options.scanner_settings,
        &mut sink,
    );

    sink.finish(start, &bucket_timezone)
}

/// Messages buffered before a batch is folded away.
///
/// Batching lets the sink reuse `prepare_submission_pricing` and
/// `validate_priced_messages` verbatim rather than reimplementing their pricing
/// rules, which is the part that would quietly diverge. Peak cost is one batch,
/// not the corpus.
// A batch holds full `UnifiedMessage` values, including their separately
// allocated strings. 65,536 made the buffer itself hundreds of megabytes on
// Copilot-heavy profiles. 4,096 amortises the existing pricing validators
// while placing a small, corpus-independent ceiling on this part of submit.
const GRAPH_SINK_BATCH: usize = 4_096;

/// Folds a graph report as messages arrive instead of collecting them.
///
/// The submit path made three passes over every message -- pricing preparation,
/// sessionization, daily aggregation -- and so had to keep ~1M of them alive at
/// once (#1209). All three are per message, so each runs as the message
/// arrives and the message is dropped: what survives is the day map, an
/// 80-byte [`sessionize::SessionSpan`] per message, and a few counters.
struct GraphSink<'a> {
    /// `Some` when the sink is fed straight from the parse and must apply the
    /// report's date filters itself; `None` when the caller already filtered.
    filter: Option<&'a ReportOptions>,
    pricing: Option<&'a pricing::PricingService>,
    requirement: GraphPricingRequirement,
    buffer: Vec<UnifiedMessage>,
    daily: aggregator::DailyFold,
    interner: sessionize::SpanInterner,
    spans: Vec<sessionize::SessionSpan>,
    /// Merged across batches by (provider, model); counts and tokens add.
    unpriced_usage: HashMap<(String, String), (usize, i64, &'static str)>,
    incomplete_cost_dates: BTreeSet<String>,
    /// First batch error, surfaced from `finish` so the outcome matches the
    /// whole-corpus path's `?` on the first failure.
    failure: Option<String>,
}

impl<'a> GraphSink<'a> {
    fn new(
        filter: Option<&'a ReportOptions>,
        pricing: Option<&'a pricing::PricingService>,
        requirement: GraphPricingRequirement,
    ) -> Self {
        Self {
            filter,
            pricing,
            requirement,
            buffer: Vec::new(),
            daily: aggregator::DailyFold::default(),
            interner: sessionize::SpanInterner::default(),
            spans: Vec::new(),
            unpriced_usage: HashMap::new(),
            incomplete_cost_dates: BTreeSet::new(),
            failure: None,
        }
    }

    fn drain_batch(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.buffer);

        let batch = match self.requirement {
            // Estimates keep their cost here. Usage that ends up at $0 because
            // nothing prices it is still listed, so the caller can say so.
            GraphPricingRequirement::Lenient => {
                if let Some(pricing) = self.pricing {
                    for message in &batch {
                        if message.cost == 0.0 && is_unpriced(pricing, message) {
                            let entry = self
                                .unpriced_usage
                                .entry((message.provider_id.clone(), message.model_id.clone()))
                                .or_insert_with(|| (0, 0, unpriced_reason(pricing, message)));
                            entry.0 = entry
                                .0
                                .saturating_add(message.message_count.max(0) as usize);
                            entry.1 = entry.1.saturating_add(message.tokens.total());
                        }
                    }
                }
                batch
            }
            GraphPricingRequirement::Submission => {
                let (mut submitted, zeroed, unpriced_usage, incomplete_cost_dates) =
                    prepare_submission_pricing(batch, self.pricing);
                for usage in unpriced_usage {
                    let entry = self
                        .unpriced_usage
                        .entry((usage.provider_id, usage.model_id))
                        .or_insert((0, 0, usage.reason));
                    entry.0 += usage.message_count;
                    entry.1 = entry.1.saturating_add(usage.total_tokens);
                }
                self.incomplete_cost_dates.extend(incomplete_cost_dates);
                // Validate only the authoritatively priced subset. The zeroed
                // messages are intentionally unpriceable; their protection is
                // the day-level completeness signal, not pretending they pass
                // this validator.
                if self.failure.is_none() {
                    if let Err(error) = validate_priced_messages(&submitted, self.pricing) {
                        self.failure = Some(error);
                    }
                }
                submitted.extend(zeroed);
                submitted
            }
        };

        for message in &batch {
            self.daily.add(message);
            if message.timestamp > 0 {
                self.spans.push(sessionize::SessionSpan::from_message(
                    message,
                    &mut self.interner,
                ));
            }
        }
    }

    fn finish(
        mut self,
        start: Instant,
        bucket_timezone: &bucket_tz::BucketTimezone,
    ) -> Result<GraphResult, String> {
        self.drain_batch();

        let mut unpriced_submission_usage: Vec<UnpricedSubmissionUsage> = self
            .unpriced_usage
            .into_iter()
            .map(
                |((provider_id, model_id), (message_count, total_tokens, reason))| {
                    UnpricedSubmissionUsage {
                        provider_id,
                        model_id,
                        message_count,
                        total_tokens,
                        reason,
                    }
                },
            )
            .collect();
        // `prepare_submission_pricing` emits these from a BTreeMap
        // keyed the same way, so sorting here keeps the reported order stable.
        unpriced_submission_usage
            .sort_by(|a, b| (&a.provider_id, &a.model_id).cmp(&(&b.provider_id, &b.model_id)));

        // A local report without any pricing data still has tokens to show.
        if matches!(self.requirement, GraphPricingRequirement::Submission) {
            require_trustworthy_unpriced_usage(self.pricing, &unpriced_submission_usage)?;
        }
        if let Some(failure) = self.failure {
            return Err(failure);
        }

        let intervals = sessionize::sessionize_spans(
            &self.spans,
            &self.interner,
            sessionize::DEFAULT_IDLE_GAP_MS,
        );
        let time_metrics =
            sessionize::compute_time_metrics(&intervals, sessionize::DEFAULT_IDLE_GAP_MS);

        // Keyed by the same zone the messages were rebucketed into. Active time
        // is joined onto contributions by date below, so a mismatch here
        // silently drops a day's active time rather than misplacing it.
        let daily_active_time =
            sessionize::compute_daily_active_time_in(&intervals, bucket_timezone);
        let contributions = self.daily.finish();

        let processing_time_ms = start.elapsed().as_millis() as u32;
        let mut result = aggregator::generate_graph_result(contributions, processing_time_ms);
        result.time_metrics = Some(time_metrics);
        result.unpriced_submission_usage = unpriced_submission_usage;
        result.incomplete_cost_dates = self.incomplete_cost_dates;

        for contribution in &mut result.contributions {
            if let Some(&ms) = daily_active_time.get(&contribution.date) {
                contribution.active_time_ms = Some(ms);
            }
        }

        Ok(result)
    }
}

impl MessageSink for GraphSink<'_> {
    fn accept(&mut self, message: UnifiedMessage) {
        // Factory Cloud rows overlap Droid's locally logged usage and are
        // org-wide aggregates, so submission carries them only on explicit
        // client selection.
        if matches!(self.requirement, GraphPricingRequirement::Submission)
            && message.client == sessions::factory_cloud::CLIENT_ID
            && self.filter.is_none_or(|options| {
                !options
                    .clients
                    .as_ref()
                    .is_some_and(|clients| clients.iter().any(|client| client == "factory-cloud"))
            })
        {
            return;
        }

        if let Some(options) = self.filter {
            if !message_passes_report_filter(&message, options) {
                return;
            }
        }
        self.buffer.push(message);
        if self.buffer.len() >= GRAPH_SINK_BATCH {
            self.drain_batch();
        }
    }
}

fn parse_all_messages_streaming_with_env_strategy<S: MessageSink>(
    home_dir: &str,
    clients: &[String],
    pricing: Option<&pricing::PricingService>,
    use_env_roots: bool,
    scanner_settings: &scanner::ScannerSettings,
    sink: &mut S,
) {
    parse_all_messages_streaming(
        home_dir,
        clients,
        pricing,
        use_env_roots,
        scanner_settings,
        SourceCachePolicy::Persistent,
        sink,
    );
}

/// Collecting form of the submit-report build, retained as the test surface for
/// [`GraphSink`]: it feeds an already-filtered `Vec` through the same sink the
/// streaming path uses, so the sink's folding, diagnostic merging and ordering
/// behaviour stay under test without a full parse. Production callers stream
/// into [`GraphSink`] directly and never collect, which is why this is
/// `#[cfg(test)]` rather than dead code.
#[cfg(test)]
fn build_graph_from_messages(
    filtered: Vec<UnifiedMessage>,
    pricing: Option<&pricing::PricingService>,
    pricing_requirement: GraphPricingRequirement,
    start: Instant,
    bucket_timezone: &bucket_tz::BucketTimezone,
) -> Result<GraphResult, String> {
    // `filtered` has already been through the report's date filters, so the
    // sink applies none of its own. Delegating rather than duplicating keeps
    // this path and the streaming one on identical aggregation code, and lets
    // this function's tests stand as the sink's correctness proof.
    let mut sink = GraphSink::new(None, pricing, pricing_requirement);
    for message in filtered {
        sink.accept(message);
    }
    sink.finish(start, bucket_timezone)
}

const ROUTING_LABEL_UNPRICED_REASON: &str =
    "generic routing label has no authoritative model-to-price mapping";
const MISSING_MODEL_PRICING_REASON: &str = "no authoritative model-to-price mapping";
const INCOMPLETE_MODEL_PRICING_REASON: &str = "pricing does not cover every populated token bucket";
const AMBIGUOUS_MODEL_PRICING_REASON: &str =
    "model price lookup is ambiguous across non-equivalent candidates";
const UNVERIFIED_MODEL_IDENTITY_REASON: &str =
    "model price match does not exactly name the requested model";
const UNVERIFIED_PROVIDER_IDENTITY_REASON: &str =
    "model price match does not establish the requested provider";

/// Routing labels name the router that served the request, never the model
/// that answered it, so they have no authoritative model-to-price mapping.
/// This defers to `lookup::is_routing_label` (lookup.rs) rather than restating
/// its `ROUTING_LABELS` list: the reason a row is zeroed has to name the same
/// labels the resolver refuses at its top, and a second copy of the list would
/// drift the moment a label is added to one side. Trimming matches for the same
/// reason — the resolver trims, so ` auto ` must not read as a routing label
/// here while being refused there. The historical `gemini-default` pair is
/// provider-scoped and lives only in this reason, not in the resolver gate.
fn is_generic_routing_label(provider_id: &str, model_id: &str) -> bool {
    (provider_id.eq_ignore_ascii_case("google")
        && model_id.trim().eq_ignore_ascii_case("gemini-default"))
        || pricing::lookup::is_routing_label(model_id)
}

fn has_positive_token_usage(tokens: &TokenBreakdown) -> bool {
    tokens.input > 0
        || tokens.output > 0
        || tokens.cache_read > 0
        || tokens.cache_write > 0
        || tokens.reasoning > 0
}

fn pricing_covers_message(pricing: &pricing::PricingService, message: &UnifiedMessage) -> bool {
    pricing.covers_usage_with_provider(
        &message.model_id,
        Some(&message.provider_id),
        &message.tokens,
    ) && message
        .route
        .as_ref()
        .and_then(|route| route.nonstandard_tier())
        .is_none_or(|tier| pricing.service_rate(message, tier).is_some())
}

fn is_unpriced(pricing: &pricing::PricingService, message: &UnifiedMessage) -> bool {
    has_positive_token_usage(&message.tokens)
        && !message.has_authoritative_cost()
        && !pricing_covers_message(pricing, message)
}

/// Why [`is_unpriced`] usage has no price, in the words shown to the user.
fn unpriced_reason(pricing: &pricing::PricingService, message: &UnifiedMessage) -> &'static str {
    use pricing::lookup::SubmissionSafetyGap;

    // Resolution is consulted before the routing-label reason, not
    // after. `custom-pricing.json` is read first by
    // `lookup_with_source_and_provider`, and stating a rate for `auto`
    // there is the user asserting the label does name something for
    // them — the escape hatch `lookup::ROUTING_LABELS` documents.
    // Checking the label first told that user their label "has no
    // authoritative model-to-price mapping" while their own file held
    // one, hiding the fixable gap (a bucket their entry omits).
    // Nothing regresses for unpriced labels: the resolver refuses
    // routing labels outright, so with no custom entry this returns
    // None and the routing-label reason still applies.
    let resolution = pricing.resolve_for_usage_with_provider(
        &message.model_id,
        Some(&message.provider_id),
        &message.tokens,
    );
    // The gap is read from the resolution that made the row
    // unpublishable rather than restated here: a lookup with a single
    // candidate is unsafe for not naming the model, and reporting it
    // as ambiguous across candidates would describe a disagreement
    // that never happened.
    let safety_gap = resolution
        .as_ref()
        .and_then(|result| result.evidence.submission_safety_gap());
    if let Some(gap) = safety_gap {
        match gap {
            SubmissionSafetyGap::PriceDisagreement => AMBIGUOUS_MODEL_PRICING_REASON,
            SubmissionSafetyGap::UnverifiedModelIdentity => UNVERIFIED_MODEL_IDENTITY_REASON,
            SubmissionSafetyGap::UnverifiedProviderIdentity => UNVERIFIED_PROVIDER_IDENTITY_REASON,
        }
    } else if resolution.is_some() {
        INCOMPLETE_MODEL_PRICING_REASON
    } else if is_generic_routing_label(&message.provider_id, &message.model_id) {
        ROUTING_LABEL_UNPRICED_REASON
    } else {
        MISSING_MODEL_PRICING_REASON
    }
}

fn prepare_submission_pricing(
    messages: Vec<UnifiedMessage>,
    pricing: Option<&pricing::PricingService>,
) -> (
    Vec<UnifiedMessage>,
    Vec<UnifiedMessage>,
    Vec<UnpricedSubmissionUsage>,
    BTreeSet<String>,
) {
    let Some(pricing) = pricing else {
        return (messages, Vec::new(), Vec::new(), BTreeSet::new());
    };

    let mut priced = Vec::with_capacity(messages.len());
    let mut zeroed = Vec::new();
    let mut unpriced_usage: std::collections::BTreeMap<
        (String, String),
        (usize, i64, &'static str),
    > = std::collections::BTreeMap::new();
    let mut incomplete_cost_dates = BTreeSet::new();

    for mut message in messages {
        if is_unpriced(pricing, &message) {
            let reason = unpriced_reason(pricing, &message);
            let entry = unpriced_usage
                .entry((message.provider_id.clone(), message.model_id.clone()))
                .or_insert((0, 0, reason));
            entry.0 = entry
                .0
                .saturating_add(message.message_count.max(0) as usize);
            entry.1 = entry.1.saturating_add(message.tokens.total());
            incomplete_cost_dates.insert(message.date.clone());
            // An unsafe estimate must not cross the submission boundary. Keep
            // the usage, but represent the unknown part honestly as zero and
            // let `costIsComplete: false` make the server preserve any higher
            // cost it already has for this day.
            message.cost = 0.0;
            message.cost_source = CostSource::Unknown;
            zeroed.push(message);
        } else {
            priced.push(message);
        }
    }

    let unpriced_usage = unpriced_usage
        .into_iter()
        .map(
            |((provider_id, model_id), (message_count, total_tokens, reason))| {
                UnpricedSubmissionUsage {
                    provider_id,
                    model_id,
                    message_count,
                    total_tokens,
                    reason,
                }
            },
        )
        .collect();
    (priced, zeroed, unpriced_usage, incomplete_cost_dates)
}

pub async fn generate_graph(options: ReportOptions) -> Result<GraphResult, String> {
    let pricing = pricing::PricingService::get_or_init().await?;
    generate_graph_with_loaded_pricing(options, Some(&pricing), GraphPricingRequirement::Lenient)
        .await
}

pub async fn generate_submission_graph(options: ReportOptions) -> Result<GraphResult, String> {
    let pricing = pricing::PricingService::get_or_init().await?;
    generate_graph_with_loaded_pricing(options, Some(&pricing), GraphPricingRequirement::Submission)
        .await
}

const UNAVAILABLE_SUBMISSION_PRICING: &str = "pricing data is unavailable for submission";

// @keep: the two conditions are load-bearing together; either alone is wrong.
/// Refuse to zero costs when no pricing dataset backs that decision.
///
/// `prepare_submission_pricing` zeroes what the pricing service cannot cover,
/// but a service with no dataset covers *nothing*, so "unpriced" and "we have
/// no prices" produce identical diagnostics. Left alone, a cold cache with no
/// network would submit every cost as zero. The completeness protocol prevents
/// a decrease on the server, but silently accepting a wholly ungrounded local
/// payload is still indistinguishable from a real all-free history.
///
/// Both conditions matter:
///
/// - Only when something needed zeroing. A batch whose messages all carry
///   provider-reported costs never consults pricing, so a missing dataset is
///   irrelevant and must not block it.
/// - Only when no dataset loaded. A populated dataset that simply lacks a price
///   for some model is the case #1053 exists to handle; failing there would
///   break autosubmit for anyone whose usage is legitimately unpriceable, which
///   is the trap #1044 documents.
///
/// This runs after classification because the unpriced-usage list is the
/// signal. It cannot move into `validate_priced_messages`, which sees only the
/// authoritatively priced subset — and when everything is zeroed that slice is
/// empty and validates trivially.
fn require_trustworthy_unpriced_usage(
    pricing: Option<&pricing::PricingService>,
    unpriced_usage: &[UnpricedSubmissionUsage],
) -> Result<(), String> {
    if unpriced_usage.is_empty() {
        return Ok(());
    }

    match pricing {
        Some(pricing) if pricing.has_pricing_data() => Ok(()),
        _ => Err(UNAVAILABLE_SUBMISSION_PRICING.to_string()),
    }
}

fn validate_priced_messages(
    messages: &[UnifiedMessage],
    pricing: Option<&pricing::PricingService>,
) -> Result<(), String> {
    let Some(pricing) = pricing else {
        return Err(UNAVAILABLE_SUBMISSION_PRICING.to_string());
    };

    // Counted rather than listed per message: a real submission repeats the
    // same handful of ids thousands of times, and the raw list buried the
    // actionable model names under hundreds of kilobytes of output (#1013).
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for message in messages {
        if !is_unpriced(pricing, message) {
            continue;
        }

        let id = if message.provider_id.is_empty() {
            message.model_id.clone()
        } else {
            format!("{}/{}", message.provider_id, message.model_id)
        };
        match counts.get_mut(&id) {
            Some(count) => *count += 1,
            None => {
                counts.insert(id.clone(), 1);
                order.push(id);
            }
        }
    }

    if order.is_empty() {
        return Ok(());
    }

    let summary = order
        .into_iter()
        .map(|id| match counts.get(&id).copied().unwrap_or(1) {
            1 => id,
            count => format!("{id} (x{count})"),
        })
        .collect::<Vec<String>>()
        .join(", ");

    Err(format!(
        "pricing is unavailable for submitted token usage: {summary}"
    ))
}

/// Per-message form of [`filter_messages_for_report`].
///
/// The report filters are three stateless predicates on `date`, so a streaming
/// caller can drop a message on arrival instead of materializing the whole
/// corpus and then retaining over it.
fn message_passes_report_filter(message: &UnifiedMessage, options: &ReportOptions) -> bool {
    if let Some(year) = &options.year {
        // Matching the prefix in place rather than building `format!("{year}-")`
        // keeps this predicate allocation-free. The streaming path runs it once
        // per parsed message, so an allocation here is one heap round-trip per
        // message on a corpus this change exists to make cheap.
        if !message
            .date
            .strip_prefix(year.as_str())
            .is_some_and(|rest| rest.starts_with('-'))
        {
            return false;
        }
    }

    if let Some(since) = &options.since {
        if message.date.as_str() < since.as_str() {
            return false;
        }
    }

    if let Some(until) = &options.until {
        if message.date.as_str() > until.as_str() {
            return false;
        }
    }

    true
}

fn is_headless_path(path: &Path, headless_roots: &[PathBuf]) -> bool {
    headless_roots.iter().any(|root| path.starts_with(root))
}

fn apply_headless_agent(message: &mut UnifiedMessage, is_headless: bool) {
    if !is_headless {
        return;
    }
    if message.client == "codex" {
        // A capture under the headless root is a `codex exec` run even when its
        // `session_meta` omits `source: "exec"` and the parser bucketed it as
        // an interactive or subagent thread, so the path wins.
        message.agent = Some(sessions::codex::CODEX_HEADLESS_AGENT.to_string());
    } else if message.agent.is_none() {
        message.agent = Some("headless".to_string());
    }
}

fn pricing_multiplier(message: &UnifiedMessage) -> f64 {
    // Zed bills hosted models at provider list price + 10%.
    // Source: https://zed.dev/docs/ai/plans-and-usage and https://zed.dev/docs/ai/models
    //
    // The multiplier is keyed on the message's `provider_id`, not on the
    // provenance of the matched LiteLLM pricing row. Today this is safe because
    // tokens's bundled LiteLLM dataset only carries upstream-provider rows
    // (anthropic, openai, google) for the underlying models. If a future
    // LiteLLM update adds rows under provider `zed.dev` that already include
    // Zed's markup, this function would double-bill — revisit by threading
    // the matched-price provenance through `apply_pricing_if_available`.
    if message.client == "zed"
        && message
            .provider_id
            .eq_ignore_ascii_case(sessions::zed::ZED_HOSTED_PROVIDER)
    {
        1.1
    } else {
        1.0
    }
}

fn apply_pricing_if_available(
    message: &mut UnifiedMessage,
    pricing: Option<&pricing::PricingService>,
) {
    if message.has_authoritative_cost() {
        return;
    }

    let Some(pricing) = pricing else {
        return;
    };

    if let Some(tier) = message
        .route
        .as_ref()
        .and_then(|route| route.nonstandard_tier())
    {
        if let Some(rate) = pricing.service_rate(message, tier) {
            let t = &message.tokens;
            message.cost = pricing::lookup::compute_cost(
                rate,
                t.input,
                t.output,
                t.cache_read,
                t.cache_write,
                t.reasoning,
            );
            message.mark_estimated_cost();
        }
        return;
    }

    let base_cost = pricing.calculate_cost_with_provider(
        &message.model_id,
        Some(&message.provider_id),
        &message.tokens,
    );
    let cache_write_1h_surcharge = if base_cost > 0.0 {
        pricing.cache_write_1h_surcharge(
            &message.model_id,
            Some(&message.provider_id),
            &message.tokens,
            message.cache_write_1h,
        )
    } else {
        0.0
    };
    let calculated_cost = (base_cost + cache_write_1h_surcharge) * pricing_multiplier(message);

    if calculated_cost > 0.0 {
        message.cost = calculated_cost;
        message.mark_estimated_cost();
    }
}

/// Merge two cross-file Claude observations without letting retained
/// provenance replace live metadata. Completeness is monotonic for usage
/// fields, while model/provider/session/workspace stay sourced from the live
/// observation. Estimated cost is then derived from that authoritative metadata
/// and the merged tokens; provider-reported cost remains immune to repricing
/// through `apply_pricing_if_available`'s authority guard.
fn merge_claude_cross_file_duplicate(
    existing: &mut UnifiedMessage,
    existing_is_retained: &mut bool,
    mut candidate: UnifiedMessage,
    candidate_is_retained: bool,
    pricing: Option<&pricing::PricingService>,
) {
    if *existing_is_retained && !candidate_is_retained {
        sessions::claudecode::merge_message_completeness(&mut candidate, existing);
        *existing = candidate;
    } else {
        sessions::claudecode::merge_message_completeness(existing, &candidate);
    }
    *existing_is_retained &= candidate_is_retained;
    existing.refresh_derived_fields();
    apply_pricing_if_available(existing, pricing);
}

fn parse_hermes_databases_with_pricing(
    db_paths: &[PathBuf],
    pricing: Option<&pricing::PricingService>,
) -> Vec<UnifiedMessage> {
    sessions::hermes::parse_hermes_databases(db_paths)
        .into_iter()
        .map(|mut msg| {
            if msg.cost <= 0.0 {
                apply_pricing_if_available(&mut msg, pricing);
            }
            msg
        })
        .collect()
}

fn resolve_local_parse_request(
    options: &LocalParseOptions,
) -> Result<(String, Vec<String>), String> {
    let home_dir = get_home_dir_string(&options.home_dir)?;
    let clients = options.clients.clone().unwrap_or_else(|| {
        let mut clients: Vec<String> = ClientId::iter()
            .filter(|c| c.parse_local())
            .map(|c| c.as_str().to_string())
            .collect();
        clients.push("synthetic".to_string());
        clients
    });
    Ok((home_dir, clients))
}

fn parse_local_unified_messages_resolved(
    options: LocalParseOptions,
    home_dir: &str,
    clients: &[String],
    pricing: Option<&pricing::PricingService>,
    cache_policy: SourceCachePolicy,
) -> Result<Vec<UnifiedMessage>, String> {
    let messages = parse_all_messages_with_pricing_with_cache_policy(
        home_dir,
        clients,
        pricing,
        options.use_env_roots,
        &options.scanner_settings,
        cache_policy,
    );
    Ok(filter_unified_messages(messages, &options))
}

#[doc(hidden)]
pub async fn parse_local_unified_messages_with_pricing(
    options: LocalParseOptions,
    pricing: Option<&pricing::PricingService>,
) -> Result<Vec<UnifiedMessage>, String> {
    let (home_dir, clients) = resolve_local_parse_request(&options)?;
    parse_local_unified_messages_resolved(
        options,
        &home_dir,
        &clients,
        pricing,
        SourceCachePolicy::Persistent,
    )
}

/// Parse local messages without reading or writing the persistent source cache.
///
/// A fresh in-memory cache is still shared by every source parsed during this
/// call, preserving normal within-call reuse and deduplication. This entry point
/// is intended for isolated callers such as integration tests.
#[doc(hidden)]
pub async fn parse_local_unified_messages_with_pricing_uncached(
    options: LocalParseOptions,
    pricing: Option<&pricing::PricingService>,
) -> Result<Vec<UnifiedMessage>, String> {
    let (home_dir, clients) = resolve_local_parse_request(&options)?;
    parse_local_unified_messages_resolved(
        options,
        &home_dir,
        &clients,
        pricing,
        SourceCachePolicy::InMemory,
    )
}

/// Thread ids of the Codex rollouts in this scan.
fn codex_rollout_threads<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> HashSet<String> {
    paths
        .filter_map(|path| sessions::codex::thread_id_from_rollout_path(path))
        .collect()
}

/// Whether a `codex exec --json` capture row is already covered by its
/// thread's rollout.
///
/// `codex exec` writes a rollout of every run under the Codex home, with a
/// timestamp and per-call usage for each turn; a `tokens headless codex`
/// capture of the same run reports those turns again, as per-turn totals.
/// Counting both doubled every captured run (and every copy of a capture
/// added another). The rollout is the better record, so a capture row only
/// counts when its thread has no rollout in the scan. Fork (missuo/tokens).
fn headless_capture_superseded(
    message: &UnifiedMessage,
    rollout_threads: &HashSet<String>,
) -> bool {
    message
        .dedup_key
        .as_deref()
        .is_some_and(|key| key.starts_with(sessions::codex::CODEX_HEADLESS_CAPTURE_KEY_PREFIX))
        && rollout_threads.contains(&message.session_id)
}

fn should_keep_deduped_message(seen_keys: &mut HashSet<String>, message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_ref()
        .is_none_or(|key| seen_keys.insert(key.clone()))
}

#[cfg(test)]
mod tests {
    use super::{
        apply_pricing_if_available, build_graph_from_messages, canonical_model_id,
        dedupe_latest_trae_messages, generate_graph_with_loaded_pricing, get_home_dir_string,
        is_generic_routing_label, merge_claude_cross_file_duplicate, message_cache,
        message_passes_report_filter, opencode_json_superseded_by_sqlite,
        parse_all_messages_with_pricing_with_cache_policy,
        parse_all_messages_with_pricing_with_env_strategy, paths, prepare_submission_pricing,
        pricing, retain_for_requested_clients, scanner, sessions, validate_priced_messages,
        ClientId, GraphPricingRequirement, GraphSink, MessageSink, ReportOptions,
        SourceCachePolicy, TokenBreakdown, UnifiedMessage, UnpricedSubmissionUsage,
        AMBIGUOUS_MODEL_PRICING_REASON, GRAPH_SINK_BATCH, INCOMPLETE_MODEL_PRICING_REASON,
        MISSING_MODEL_PRICING_REASON, ROUTING_LABEL_UNPRICED_REASON,
        UNVERIFIED_MODEL_IDENTITY_REASON, UNVERIFIED_PROVIDER_IDENTITY_REASON,
    };
    use serial_test::serial;
    use std::collections::{BTreeSet, HashMap, HashSet};
    use std::io::Write;
    use std::path::Path;

    #[test]
    fn graph_sink_keeps_only_one_bounded_pricing_batch() {
        let mut sink = GraphSink::new(None, None, GraphPricingRequirement::Lenient);
        for timestamp in 1..=(GRAPH_SINK_BATCH * 2 + 1) {
            sink.accept(UnifiedMessage::new(
                "copilot",
                "gpt-4o",
                "openai",
                "bounded",
                timestamp as i64,
                TokenBreakdown {
                    input: 1,
                    ..Default::default()
                },
                0.0,
            ));
        }

        assert_eq!(sink.buffer.len(), 1);
        assert_eq!(sink.spans.len(), GRAPH_SINK_BATCH * 2);
    }

    #[test]
    fn submission_merges_unpriced_usage_across_bounded_batches() {
        let messages: Vec<UnifiedMessage> = (0..=GRAPH_SINK_BATCH)
            .map(|offset| {
                UnifiedMessage::new(
                    "copilot",
                    "unlisted-model",
                    "github-copilot",
                    "bounded",
                    1_736_510_400_000 + offset as i64,
                    TokenBreakdown {
                        input: 2,
                        output: 1,
                        ..Default::default()
                    },
                    0.0,
                )
            })
            .collect();
        let pricing = pricing::PricingService::new(unrelated_litellm_dataset(), HashMap::new());

        let graph = build_graph_from_messages(
            messages,
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("unpriced rows should be zeroed and retained across every batch");

        let expected_tokens = (GRAPH_SINK_BATCH as i64 + 1) * 3;
        assert_eq!(graph.summary.total_tokens, expected_tokens);
        assert_eq!(graph.summary.total_cost, 0.0);
        assert_eq!(graph.contributions.len(), 1);
        assert_eq!(graph.incomplete_cost_dates.len(), 1);
        assert!(
            graph
                .incomplete_cost_dates
                .contains(&graph.contributions[0].date),
            "the retained zero-cost batch must mark its day as incomplete"
        );
        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0].message_count,
            GRAPH_SINK_BATCH + 1
        );
        assert_eq!(
            graph.unpriced_submission_usage[0].total_tokens,
            expected_tokens
        );
    }

    /// Issue #206: a Magpie route label went out at $0 without a warning.
    #[test]
    fn report_graph_lists_zero_cost_usage_that_has_no_price() {
        let usage = |provider: &str, model: &str, offset: i64, cost: f64| {
            UnifiedMessage::new(
                "alma",
                model,
                provider,
                "session",
                1_736_510_400_000 + offset,
                TokenBreakdown {
                    input: 100_000,
                    output: 1_000,
                    ..Default::default()
                },
                cost,
            )
        };
        let mut free = usage("gateway", "declared-free", 1, 0.0);
        free.mark_provider_reported_cost();
        let mut messages = vec![
            // Priced by an estimate: the cost stays, and it is not listed.
            usage("gateway", "estimated-model", 2, 1.5),
            free,
        ];
        // More than one batch, so the counts also have to add up across them.
        messages.extend(
            (0..=GRAPH_SINK_BATCH as i64)
                .map(|offset| usage("magpie", "group/gemini-4-neon", 10 + offset, 0.0)),
        );
        let build = |pricing: &pricing::PricingService| {
            build_graph_from_messages(
                messages.clone(),
                Some(pricing),
                GraphPricingRequirement::Lenient,
                std::time::Instant::now(),
                &crate::bucket_tz::BucketTimezone::Local,
            )
            .expect("a report never fails for lack of a price")
        };

        let pricing = pricing::PricingService::new(unrelated_litellm_dataset(), HashMap::new());
        let graph = build(&pricing);
        assert_eq!(graph.summary.total_cost, 1.5);
        assert!(graph.incomplete_cost_dates.is_empty());
        let count = GRAPH_SINK_BATCH + 1;
        assert_eq!(
            graph.unpriced_submission_usage,
            vec![UnpricedSubmissionUsage {
                provider_id: "magpie".to_string(),
                model_id: "group/gemini-4-neon".to_string(),
                message_count: count,
                total_tokens: count as i64 * 101_000,
                reason: ROUTING_LABEL_UNPRICED_REASON,
            }]
        );

        // Without any pricing data, `tokens submit` still works as before.
        let no_data = pricing::PricingService::new(HashMap::new(), HashMap::new());
        assert_eq!(
            build(&no_data).summary.total_tokens,
            graph.summary.total_tokens
        );
    }

    #[test]
    fn token_breakdown_add_assign_includes_every_field() {
        let mut total = TokenBreakdown {
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write: 4,
            reasoning: 5,
        };
        total += &TokenBreakdown {
            input: 10,
            output: 20,
            cache_read: 30,
            cache_write: 40,
            reasoning: 50,
        };

        assert_eq!(
            total,
            TokenBreakdown {
                input: 11,
                output: 22,
                cache_read: 33,
                cache_write: 44,
                reasoning: 55,
            }
        );
    }

    #[test]
    fn token_breakdown_add_assign_saturates_each_field() {
        let mut total = TokenBreakdown {
            input: i64::MAX,
            output: i64::MIN,
            cache_read: i64::MAX - 1,
            cache_write: i64::MIN + 1,
            reasoning: 100,
        };
        total += &TokenBreakdown {
            input: 1,
            output: -1,
            cache_read: 10,
            cache_write: -10,
            reasoning: 23,
        };

        assert_eq!(total.input, i64::MAX);
        assert_eq!(total.output, i64::MIN);
        assert_eq!(total.cache_read, i64::MAX);
        assert_eq!(total.cache_write, i64::MIN);
        assert_eq!(total.reasoning, 123);
    }

    fn parse_all_messages_with_pricing(
        home_dir: &str,
        clients: &[String],
        pricing: Option<&pricing::PricingService>,
    ) -> Vec<UnifiedMessage> {
        parse_all_messages_with_pricing_with_env_strategy(
            home_dir,
            clients,
            pricing,
            false,
            &scanner::ScannerSettings::default(),
        )
    }

    #[test]
    fn amp_reconciles_account_usage_after_thread_cache_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let threads = scanner::amp_sync_cache_root(home, false);
        let daily = threads.with_file_name("daily");
        std::fs::create_dir_all(&threads).unwrap();
        std::fs::create_dir_all(&daily).unwrap();
        std::fs::write(threads.join("T-a.json"), r#"{"id":"T-a","messages":[
            {"role":"assistant","usage":{"timestamp":"2026-01-01T16:00:00Z","model":"claude-opus-5-6","inputTokens":4}},
            {"role":"assistant","usage":{"timestamp":"2026-01-01T17:00:00Z","model":"group/grok-4.7","cacheCreationInputTokens":11}},
            {"role":"assistant","usage":{"timestamp":"2026-01-02T16:00:00Z","model":"claude-opus-5-6","inputTokens":30}}
        ]}"#).unwrap();
        let scan = || {
            parse_all_messages_with_pricing_with_env_strategy(
                home,
                &["amp".into()],
                None,
                false,
                &scanner::ScannerSettings {
                    bucket_timezone: Some("Asia/Singapore".into()),
                    ..Default::default()
                },
            )
        };
        assert_eq!(scan().len(), 3);
        let save = |input| {
            let day = sessions::amp::DailyUsage {
                start: 1767283200000,
                end: 1767369600000,
                fetched: 1767370000000,
                models: [
                    (
                        "Opus 5.6".into(),
                        TokenBreakdown {
                            input,
                            ..Default::default()
                        },
                    ),
                    (
                        "Grok 4.7".into(),
                        TokenBreakdown {
                            input: 12,
                            ..Default::default()
                        },
                    ),
                    (
                        "Haiku 5.5".into(),
                        TokenBreakdown {
                            output: 7,
                            ..Default::default()
                        },
                    ),
                ]
                .into(),
            };
            std::fs::write(
                daily.join("2026-01-02.json"),
                serde_json::to_vec(&day).unwrap(),
            )
            .unwrap();
        };
        save(9);
        let rows = scan();
        assert_eq!(rows.iter().map(|m| m.tokens.total()).sum::<i64>(), 58);
        assert!(rows
            .iter()
            .any(|m| m.session_id == "T-a" && m.tokens.input == 4));
        assert!(rows.iter().any(|m| m.model_id == "claude-opus-5-6"
            && m.tokens.input == 5
            && m.message_count == 0));
        assert!(rows
            .iter()
            .any(|m| m.model_id == "grok-4.7" && m.tokens.input == 12));
        assert!(rows
            .iter()
            .any(|m| m.model_id == "claude-haiku-5-5" && m.tokens.output == 7));
        // A stale account snapshot must not shrink a newer thread export.
        save(3);
        assert_eq!(scan().iter().map(|m| m.tokens.total()).sum::<i64>(), 45);
    }

    fn large_prime_contents(input: i64, child_input: i64) -> String {
        const FILE_BYTES: usize = 100_000;
        const SEMANTIC_OFFSET: usize = 10_000;
        let before_padding = r#"{"type":"session","version":3,"id":"legacy","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","parentId":null,"timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-response","padding":""#;
        let before_semantic = r#"","usage":{"#;
        let padding_bytes = SEMANTIC_OFFSET
            .checked_sub(before_padding.len() + before_semantic.len())
            .unwrap();
        let mut contents = String::with_capacity(FILE_BYTES);
        contents.push_str(before_padding);
        contents.push_str(&"p".repeat(padding_bytes));
        contents.push_str(before_semantic);
        assert_eq!(contents.len(), SEMANTIC_OFFSET);
        contents.push_str(&format!(
            r#""input":{input},"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":{}}}}}}}
{{"type":"child_usage_attributed","id":"usage-1","parentId":"parent","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{{"input":{child_input},"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":{child_input}}},"aggregateUsage":{{"input":{input},"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":{}}},"origin":"spawn_task"}}
"#,
            input + 10,
            input + 10,
        ));
        let tail_prefix = r#"{"type":"ignored","padding":""#;
        let tail_suffix = "\"}\n";
        let tail_bytes = FILE_BYTES
            .checked_sub(contents.len() + tail_prefix.len() + tail_suffix.len())
            .unwrap();
        contents.push_str(tail_prefix);
        contents.push_str(&"t".repeat(tail_bytes));
        contents.push_str(tail_suffix);
        assert_eq!(contents.len(), FILE_BYTES);
        contents
    }

    fn home_guard() -> crate::paths::test_env::EnvGuard {
        crate::paths::test_env::EnvGuard::capture(&["HOME"])
    }

    /// Point the message-cache root at a scratch directory for as long as the
    /// returned guard is alive.
    ///
    /// Redirecting `HOME` is enough on Unix and does nothing on Windows:
    /// `paths::get_config_dir` resolves the Windows root through
    /// `dirs::config_dir()`, a known-folder lookup that reads no environment
    /// variable at all. Every test in this module then shared one real
    /// `%APPDATA%\tokens\cache` and loaded back the shards its neighbours had
    /// written, so the counts came out higher than the entries the test itself
    /// inserted — and which neighbours had run first decided by how much.
    ///
    /// `TOKENS_CONFIG_DIR` is the override `paths.rs` documents for exactly
    /// this ("CI sandbox, tests, isolated profile") and it is consulted first on
    /// every platform. On Unix it names the directory the `HOME` redirect
    /// already produced, so nothing moves there; it also pins the root against a
    /// globally-set `XDG_CONFIG_HOME`, which a `HOME`-only redirect leaks past
    /// on Linux runners.
    ///
    /// That reach is exactly why the restore has to be a `Drop` guard rather
    /// than a trailing call. The `HOME`-only redirect this replaced was inert
    /// on Windows, so leaking it past a panicking assertion cost nothing there;
    /// `TOKENS_CONFIG_DIR` is consulted first on *every* platform, so a leaked
    /// one points every later test in the binary at a `TempDir` that has already
    /// been dropped — the cross-test contamination this redirect exists to
    /// remove, reintroduced one layer down. `serial_test` does not help: it
    /// prevents overlap, not inheritance.
    #[must_use = "the redirect is undone as soon as the guard drops; bind it to a \
                  named variable that outlives the test body"]
    fn redirect_cache_home(home: &std::path::Path) -> crate::paths::test_env::EnvGuard {
        let mut env = crate::paths::test_env::EnvGuard::capture(&["HOME", "TOKENS_CONFIG_DIR"]);
        point_cache_home(&mut env, home);
        env
    }

    /// Re-aim a live [`redirect_cache_home`] at a different scratch directory.
    ///
    /// The tests that compare a warm cache against a cold one switch roots
    /// mid-body, and one switches back again to assert on the first root. They
    /// want a re-point, not a nested guard: the guard already holds the values
    /// from before the *first* redirect, and restoring those once at scope exit
    /// is the correct end state no matter how many times the root moved.
    fn point_cache_home(env: &mut crate::paths::test_env::EnvGuard, home: &std::path::Path) {
        env.set("HOME", home);
        env.set("TOKENS_CONFIG_DIR", home.join(".config").join("tokens"));
    }

    /// A client's scan root under `home`, spelled the way a scan will spell it.
    ///
    /// `ClientDef::resolve_path` pushes each relative component with the
    /// platform separator (#1048), so on Windows a discovered file reads
    /// `C:\home\.claude\projects\demo\session.jsonl`. A fixture that builds the
    /// same file with `Path::join` gets a mixed spelling (`C:\home\.claude/projects\...`)
    /// — the same file, a different string.
    ///
    /// That difference is invisible until a test seeds the message cache by
    /// hand and expects the next scan to find it, because `CachedPath` keys on
    /// the OS string as written: two spellings are two keys, so the seeded
    /// entry is never read and the parse silently falls back to a cold parse.
    /// Seeding under the spelling the scan produces is what these tests mean.
    /// Whether the cache *ought* to fold the two spellings into one key is a
    /// separate question about the product; nothing here depends on the answer.
    fn client_scan_root(home: &std::path::Path, client: ClientId) -> std::path::PathBuf {
        std::path::PathBuf::from(
            client
                .data()
                .resolve_path_with_env_strategy(&home.to_string_lossy(), false),
        )
    }

    /// An explicit `--home` outranks every environment lookup. Pinned so the
    /// reordering that routed the fallback through `paths::home_dir` cannot
    /// quietly promote the resolver above the caller's own argument.
    #[test]
    #[serial]
    fn get_home_dir_string_prefers_the_explicit_option() {
        let mut env = home_guard();
        env.set("HOME", "/tmp/tokens-env-home");
        assert_eq!(
            get_home_dir_string(&Some("/tmp/tokens-explicit-home".to_string())),
            Ok("/tmp/tokens-explicit-home".to_string())
        );
    }

    /// The bypass this test exists for: reading `$HOME` directly meant an
    /// exported-but-blank value won outright and produced `Ok("")`. Every
    /// consumer builds scan roots with `format!("{home}/...")`, so an empty
    /// home turns each of them into an absolute path from the filesystem root
    /// — `/.codex/sessions` rather than `~/.codex/sessions`.
    ///
    /// `paths::home_dir` delegates to `dirs`, which treats a blank `HOME` as
    /// unset and falls back to the passwd entry, so the empty string can no
    /// longer escape. Asserting "not `Ok("")`" rather than a concrete path
    /// keeps this honest on a runner with no passwd home, where the correct
    /// answer is the `Err` arm.
    #[test]
    #[serial]
    fn get_home_dir_string_never_returns_an_empty_home() {
        let mut env = home_guard();
        env.set("HOME", "");
        let resolved = get_home_dir_string(&None);
        assert_ne!(
            resolved,
            Ok(String::new()),
            "a blank HOME must not resolve to the empty string; \
             every caller joins it into a scan root"
        );
    }

    /// MSYS2, Cygwin and Git Bash export `HOME=/home/<user>` on Windows.
    /// Returning that verbatim points the model, monthly, hourly and local
    /// parsers at `C:\home\<user>` — `Path` reads the leading `/` as the root
    /// of the current drive — so a Git Bash user sees none of their own usage.
    /// `paths::home_dir` rejects the shape; this test pins that
    /// `get_home_dir_string` actually goes through it rather than around it.
    ///
    /// Windows-only by construction: `/home/runner` is a legitimate absolute
    /// path on macOS and the resolver rightly honors it there. It does run —
    /// on the `windows-latest` leg this PR adds.
    #[test]
    #[serial]
    #[cfg(windows)]
    fn get_home_dir_string_ignores_a_posix_shaped_home_on_windows() {
        let mut env = home_guard();
        env.set("HOME", "/home/runner");
        let resolved = get_home_dir_string(&None);
        assert_ne!(
            resolved,
            Ok("/home/runner".to_string()),
            "a POSIX-shaped HOME must not reach the scanners on Windows"
        );
    }

    #[test]
    fn token_total_saturates_on_overlarge_buckets() {
        // Multiple clamped (i64::MAX) buckets from a corrupt source must
        // saturate rather than overflow when summed.
        let t = TokenBreakdown {
            input: i64::MAX,
            output: i64::MAX,
            cache_read: i64::MAX,
            cache_write: 0,
            reasoning: 0,
        };
        assert_eq!(t.total(), i64::MAX);
    }

    fn make_workbuddy_message(
        session_id: &str,
        timestamp: i64,
        input: i64,
        dedup_key: &str,
    ) -> UnifiedMessage {
        let mut msg = UnifiedMessage::new(
            "workbuddy",
            "glm-5.2",
            "zai",
            session_id,
            timestamp,
            TokenBreakdown {
                input,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );
        msg.dedup_key = Some(dedup_key.to_string());
        msg
    }

    fn make_trae_message(
        session_id: &str,
        timestamp: i64,
        dedup_key: Option<&str>,
        cost: f64,
    ) -> UnifiedMessage {
        UnifiedMessage::new_with_dedup(
            "trae",
            "gpt-5.2",
            "openai",
            session_id,
            timestamp,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cost,
            dedup_key.map(str::to_string),
        )
    }

    fn parse_workbuddy_usage_fixture(
        path: &Path,
        session: &str,
        rows: &[(&str, Option<&str>, i64)],
    ) -> Vec<UnifiedMessage> {
        let lines: String = rows
            .iter()
            .map(|(event, provider_message, input)| {
                let record = serde_json::json!({
                    "id": event,
                    "type": "function_call",
                    "sessionId": session,
                    "timestamp": 1782883200000_i64,
                    "providerData": {
                        "messageId": provider_message,
                        "requestModelId": "glm-5.2",
                        "rawUsage": {"prompt_tokens": input, "completion_tokens": 5}
                    }
                });
                format!("{record}\n")
            })
            .collect();
        std::fs::write(path, lines).unwrap();
        crate::sessions::workbuddy::parse_workbuddy_file(path)
    }

    #[test]
    fn workbuddy_counts_a_copied_provider_call_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut detailed = Vec::new();
        for (file, session, event, provider_message) in [
            (
                "original",
                "original",
                "original-event",
                Some("provider-message"),
            ),
            ("copy", "copy", "original-event", Some("provider-message")),
            (
                "overlap",
                "original",
                "another-record",
                Some("provider-message"),
            ),
            (
                "other-call",
                "other-call",
                "different-event",
                Some("provider-message"),
            ),
            ("no-provider-a", "no-provider-a", "local-event", None),
            ("no-provider-b", "no-provider-b", "local-event", None),
        ] {
            let messages = parse_workbuddy_usage_fixture(
                &dir.path().join(format!("{file}.jsonl")),
                session,
                &[(event, provider_message, 10)],
            );
            assert_eq!(messages.len(), 1);
            detailed.extend(messages);
        }
        for order in [[0, 1, 2], [1, 2, 0], [2, 1, 0], [2, 0, 1]] {
            let rows = order
                .into_iter()
                .chain(3..detailed.len())
                .map(|index| detailed[index].clone())
                .collect();
            let merged = super::merge_workbuddy_messages(rows, Vec::new());
            assert_eq!(merged.len(), 4, "file order {order:?}");
            assert_eq!(merged.iter().map(|m| m.tokens.total()).sum::<i64>(), 60);
            for session in ["other-call", "no-provider-a", "no-provider-b"] {
                assert!(merged.iter().any(|message| message.session_id == session));
            }
        }
    }

    #[test]
    fn workbuddy_matches_copies_of_rows_folded_within_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let smaller = ("copied-event", Some("provider-message"), 10);
        let larger = ("overlapping-event", Some("provider-message"), 20);
        let copy =
            parse_workbuddy_usage_fixture(&dir.path().join("copy.jsonl"), "copy", &[smaller]);
        for rows in [[smaller, larger], [larger, smaller]] {
            let mut original = parse_workbuddy_usage_fixture(
                &dir.path().join("original.jsonl"),
                "original",
                &rows,
            );
            assert_eq!(original.len(), 1);
            original.extend(copy.iter().cloned());
            let merged = super::merge_workbuddy_messages(original, Vec::new());
            assert_eq!(merged.len(), 1, "record order {rows:?}");
            assert_eq!(merged[0].tokens.total(), 25);
        }
    }

    #[test]
    fn workbuddy_keeps_the_larger_copy_in_either_scan_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut detailed = Vec::new();
        for (session, input) in [("copy", 10), ("original", 20)] {
            detailed.extend(parse_workbuddy_usage_fixture(
                &dir.path().join(format!("{session}.jsonl")),
                session,
                &[("same-event", Some("provider-message"), input)],
            ));
        }
        for rows in [detailed.clone(), detailed.into_iter().rev().collect()] {
            let merged = super::merge_workbuddy_messages(rows, Vec::new());
            assert_eq!(merged.len(), 1);
            assert_eq!(merged[0].tokens.total(), 25);
        }
    }

    #[test]
    fn workbuddy_fallback_dedups_by_session_not_date() {
        const DAY1: i64 = 1_782_883_200_000;
        const DAY2: i64 = 1_782_969_600_000;

        // Session A has detailed coverage on DAY1.
        let detailed = vec![make_workbuddy_message(
            "sess-A",
            DAY1,
            100,
            "workbuddy:detailed-A",
        )];
        let fallback = vec![
            // Session A's cumulative SQLite aggregate is dated DAY2 (updated_at)
            // even though its detailed activity was DAY1. The old date-overlap
            // check kept it, double-counting the whole session on DAY2.
            make_workbuddy_message("sess-A", DAY2, 5000, "workbuddy:fallback-A"),
            // Session B has NO detailed coverage but its aggregate shares DAY1
            // with session A's detail. The old check dropped it, losing usage.
            make_workbuddy_message("sess-B", DAY1, 2000, "workbuddy:fallback-B"),
        ];

        let merged = super::merge_workbuddy_messages(detailed, fallback);

        // Detailed A kept; fallback A dropped (session covered); fallback B kept.
        assert_eq!(merged.len(), 2);
        assert!(merged
            .iter()
            .any(|message| message.dedup_key.as_deref() == Some("workbuddy:detailed-A")));
        assert!(merged
            .iter()
            .any(|message| message.dedup_key.as_deref() == Some("workbuddy:fallback-B")));
        assert!(!merged
            .iter()
            .any(|message| message.dedup_key.as_deref() == Some("workbuddy:fallback-A")));
    }

    #[test]
    fn workbuddy_fallback_kept_when_no_detailed_messages() {
        // With zero detailed coverage, every fallback session survives.
        let fallback = vec![
            make_workbuddy_message("sess-A", 1_782_883_200_000, 1000, "workbuddy:fallback-A"),
            make_workbuddy_message("sess-B", 1_782_969_600_000, 2000, "workbuddy:fallback-B"),
        ];

        let merged = super::merge_workbuddy_messages(Vec::new(), fallback);

        assert_eq!(merged.len(), 2);
    }

    #[allow(clippy::too_many_arguments)]
    fn build_opencode_sqlite_payload(
        created_ms: f64,
        completed_ms: f64,
        input: i64,
        output: i64,
        reasoning: i64,
        cache_read: i64,
        cache_write: i64,
        cost: f64,
    ) -> String {
        format!(
            r#"{{
                "role": "assistant",
                "modelID": "claude-sonnet-4",
                "providerID": "anthropic",
                "cost": {cost},
                "tokens": {{
                    "input": {input},
                    "output": {output},
                    "reasoning": {reasoning},
                    "cache": {{ "read": {cache_read}, "write": {cache_write} }}
                }},
                "time": {{ "created": {created_ms}, "completed": {completed_ms} }},
                "mode": "build"
            }}"#
        )
    }

    fn create_opencode_sqlite_db(db_path: &std::path::Path) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                data TEXT NOT NULL
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn test_canonical_model_id() {
        assert_eq!(
            canonical_model_id("claude-opus-4-5-20251101"),
            "claude-opus-4-5"
        );
        assert_eq!(
            canonical_model_id("claude-sonnet-4-5-20250929"),
            "claude-sonnet-4-5"
        );
        assert_eq!(
            canonical_model_id("claude-sonnet-4-20250514"),
            "claude-sonnet-4"
        );

        assert_eq!(canonical_model_id("claude-opus-4.5"), "claude-opus-4-5");
        assert_eq!(canonical_model_id("claude-sonnet-4.5"), "claude-sonnet-4-5");
        assert_eq!(canonical_model_id("claude-opus-4.6"), "claude-opus-4-6");
        assert_eq!(
            canonical_model_id("anthropic/claude-4-6-sonnet"),
            "claude-sonnet-4-6"
        );
        assert_eq!(
            canonical_model_id("anthropic/claude-4-5-haiku"),
            "claude-haiku-4-5"
        );
        assert_eq!(
            canonical_model_id("anthropic/claude-4-6-opus"),
            "claude-opus-4-6"
        );

        assert_eq!(canonical_model_id("gpt-5.2"), "gpt-5.2");
        assert_eq!(canonical_model_id("gpt-5.4(xhigh)"), "gpt-5.4");
        assert_eq!(canonical_model_id("gpt-5.4(high)"), "gpt-5.4");
        assert_eq!(canonical_model_id("gpt-5.4(minimal)"), "gpt-5.4");
        assert_eq!(canonical_model_id("gpt-5.4(auto)"), "gpt-5.4");
        assert_eq!(canonical_model_id("gpt-5.4(none)"), "gpt-5.4");
        assert_eq!(
            canonical_model_id("gpt-5.4(weirdgarbage)"),
            "gpt-5.4(weirdgarbage)"
        );
        assert_eq!(
            canonical_model_id("claude-sonnet-4.5(high)"),
            "claude-sonnet-4-5"
        );
        assert_eq!(canonical_model_id("gemini-3-pro(auto)"), "gemini-3-pro");
        assert_eq!(canonical_model_id("gemini-2.5-pro"), "gemini-2.5-pro");

        assert_eq!(
            canonical_model_id("claude-opus-4-5-high"),
            "claude-opus-4-5-high"
        );
        assert_eq!(
            canonical_model_id("claude-opus-4-5-thinking-high"),
            "claude-opus-4-5-thinking-high"
        );
        assert_eq!(
            canonical_model_id("claude-sonnet-4-5-high"),
            "claude-sonnet-4-5-high"
        );

        assert_eq!(canonical_model_id("claude-4-sonnet"), "claude-4-sonnet");
        assert_eq!(
            canonical_model_id("claude-4-opus-thinking"),
            "claude-4-opus-thinking"
        );

        assert_eq!(canonical_model_id("big-pickle"), "big-pickle");
        assert_eq!(canonical_model_id("grok-code"), "grok-code");

        assert_eq!(
            canonical_model_id("claude-opus-4.5-20251101"),
            "claude-opus-4-5"
        );
    }

    #[test]
    fn test_retain_for_requested_clients_keeps_original_client_matches() {
        let requested: HashSet<&str> = HashSet::from(["opencode"]);
        assert!(retain_for_requested_clients(
            "opencode",
            "gpt-4o",
            "anthropic",
            &requested
        ));
        assert!(!retain_for_requested_clients(
            "claude",
            "gpt-4o",
            "anthropic",
            &requested
        ));
    }

    #[test]
    fn test_retain_for_requested_clients_accepts_synthetic_gateway_traffic() {
        let requested: HashSet<&str> = HashSet::from(["synthetic"]);
        assert!(retain_for_requested_clients(
            "opencode",
            "hf:deepseek-ai/DeepSeek-V3-0324",
            "unknown",
            &requested
        ));
        assert!(retain_for_requested_clients(
            "synthetic",
            "deepseek-v3-0324",
            "synthetic",
            &requested
        ));
        assert!(!retain_for_requested_clients(
            "opencode",
            "gpt-4o",
            "anthropic",
            &requested
        ));
    }

    #[test]
    fn test_retain_for_requested_clients_preserves_kilo_split() {
        let kilocode_only: HashSet<&str> = HashSet::from(["kilocode"]);
        assert!(retain_for_requested_clients(
            "kilocode",
            "gpt-5",
            "openai",
            &kilocode_only
        ));
        assert!(!retain_for_requested_clients(
            "kilo",
            "gpt-5",
            "openai",
            &kilocode_only
        ));

        let kilo_only: HashSet<&str> = HashSet::from(["kilo"]);
        assert!(retain_for_requested_clients(
            "kilo", "gpt-5", "openai", &kilo_only
        ));
        assert!(!retain_for_requested_clients(
            "kilocode", "gpt-5", "openai", &kilo_only
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_cursor_parse_path_reprices_missing_cost_composer_1_5_rows() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let temp_dir = tempfile::TempDir::new().unwrap();
        let cursor_cache_dir = std::path::PathBuf::from(
            ClientId::Cursor
                .data()
                .resolve_path_with_env_strategy(&temp_dir.path().to_string_lossy(), false),
        );
        std::fs::create_dir_all(&cursor_cache_dir).unwrap();

        let csv = r#"Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
"2026-03-04T12:00:00.000Z","Included","Composer 1.5","No","1200","1000","5000","2000","8000","Included""#;
        std::fs::write(cursor_cache_dir.join("usage.csv"), csv).unwrap();

        let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());
        let messages = parse_all_messages_with_pricing(
            temp_dir.path().to_str().unwrap(),
            &["cursor".to_string()],
            Some(&pricing),
        );

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "cursor");
        assert_eq!(messages[0].model_id, "Composer 1.5");
        assert!(messages[0].cost > 0.0);
        assert!(!messages[0].has_authoritative_cost());
    }

    #[test]
    #[serial_test::serial]
    fn test_cursor_cached_lane_matches_cold_parse_on_warm_hit() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let cursor_cache_dir = std::path::PathBuf::from(
            ClientId::Cursor
                .data()
                .resolve_path_with_env_strategy(&source_home.path().to_string_lossy(), false),
        );
        std::fs::create_dir_all(&cursor_cache_dir).unwrap();
        let usage_path = cursor_cache_dir.join("usage.csv");

        let csv = r#"Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
"2026-03-04T12:00:00.000Z","Included","Composer 1.5","No","1200","1000","5000","2000","8000","0""#;
        std::fs::write(&usage_path, csv).unwrap();

        let mut litellm = HashMap::new();
        litellm.insert(
            "composer-1.5".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                cache_read_input_token_cost: Some(0.0001),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let _parse_counter =
            sessions::cursor::register_parse_cursor_file_counter(source_home.path());

        let cold = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["cursor".to_string()],
            Some(&pricing),
        );
        assert_eq!(cold.len(), 1);
        assert_eq!(cold[0].cost, 0.0);
        assert!(cold[0].has_authoritative_cost());
        assert_eq!(
            sessions::cursor::parse_cursor_file_call_count(source_home.path()),
            1,
            "cold parse should invoke the Cursor parser once"
        );

        let persisted = message_cache::SourceMessageCache::load();
        let cached = persisted
            .get(
                message_cache::CacheIdentity::for_client(ClientId::Cursor),
                &usage_path,
            )
            .expect("cold parse should persist the Cursor source entry");
        assert_eq!(cached.messages.len(), 1);

        let warm = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["cursor".to_string()],
            Some(&pricing),
        );
        assert_eq!(warm.len(), 1);
        assert_eq!(warm[0].cost, 0.0);
        assert!(warm[0].has_authoritative_cost());
        assert_eq!(warm, cold);
        assert_eq!(
            sessions::cursor::parse_cursor_file_call_count(source_home.path()),
            1,
            "warm cache hit must not invoke the Cursor parser again"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_antigravity_conversation_databases_use_the_source_cache() {
        use sessions::antigravity_cli::tests::{build_row, write_conversation};

        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path().to_str().unwrap();

        let desktop_dir = source_home.path().join(".gemini/antigravity/conversations");
        let cli_dir = std::path::PathBuf::from(
            ClientId::AntigravityCli
                .data()
                .resolve_path_with_env_strategy(home, false),
        );
        std::fs::create_dir_all(&desktop_dir).unwrap();
        std::fs::create_dir_all(&cli_dir).unwrap();
        let desktop_db = desktop_dir.join("desktop.db");
        let cli_db = cli_dir.join("cli.db");
        let fork_db = cli_dir.join("fork.db");
        write_conversation(
            &desktop_db,
            &[build_row(Some("gemini-3-flash-a"), None, "resp-desktop")],
        );
        let shared = build_row(Some("gemini-3-flash-a"), None, "resp-cli");
        write_conversation(&cli_db, std::slice::from_ref(&shared));
        write_conversation(
            &fork_db,
            &[
                shared,
                build_row(Some("gemini-3-flash-a"), None, "resp-fork"),
            ],
        );

        let clients = ["antigravity".to_string(), "antigravity-cli".to_string()];
        let cold = parse_all_messages_with_pricing(home, &clients, None);
        assert_eq!(cold.len(), 3);
        assert!(cold
            .iter()
            .any(|m| m.dedup_key.as_deref() == Some("resp-fork")));

        let persisted = message_cache::SourceMessageCache::load();
        for (client, db) in [
            (ClientId::Antigravity, &desktop_db),
            (ClientId::AntigravityCli, &cli_db),
            (ClientId::AntigravityCli, &fork_db),
        ] {
            assert!(
                persisted
                    .get(message_cache::CacheIdentity::for_client(client), db)
                    .is_some(),
                "a cold scan should cache {}",
                db.display()
            );
        }

        let warm = parse_all_messages_with_pricing(home, &clients, None);
        assert_eq!(warm, cold);

        // A new generation rewrites the database; the cached entry must not
        // hide it.
        let conn = rusqlite::Connection::open(&desktop_db).unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data, size) VALUES (1, ?1, 0)",
            rusqlite::params![build_row(Some("gemini-3-flash-a"), None, "resp-desktop-2")],
        )
        .unwrap();
        drop(conn);
        let refreshed = parse_all_messages_with_pricing(home, &clients, None);
        assert_eq!(refreshed.len(), 4);
    }

    #[test]
    #[serial_test::serial]
    fn test_lmstudio_lane_deduplicates_files_and_preserves_zero_cost_on_cache_hits() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let logs = source_home.path().join(".lmstudio/server-logs/2026-07");
        std::fs::create_dir_all(&logs).unwrap();

        let response = |id: &str, prompt: i64, completion: i64| {
            format!(
                "[2026-07-09 10:00:00][INFO][fixture-model]\n{}\n",
                serde_json::json!({
                    "id": id,
                    "model": "fixture-model",
                    "usage": {
                        "prompt_tokens": prompt,
                        "completion_tokens": completion,
                        "total_tokens": prompt + completion
                    }
                })
            )
        };
        std::fs::write(
            logs.join("first.log"),
            format!(
                "{}{}",
                response("chatcmpl-shared", 7, 3),
                response("chatcmpl-distinct", 14, 6)
            ),
        )
        .unwrap();
        std::fs::write(logs.join("mirrored.log"), response("chatcmpl-shared", 7, 3)).unwrap();

        let mut litellm = HashMap::new();
        litellm.insert(
            "fixture-model".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(1.0),
                output_cost_per_token: Some(1.0),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let clients = ["lmstudio".to_string()];

        let cold = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &clients,
            Some(&pricing),
        );
        assert_eq!(cold.len(), 2);
        assert_eq!(
            cold.iter()
                .map(|message| message.tokens.total())
                .sum::<i64>(),
            30
        );
        assert!(cold
            .iter()
            .all(|message| message.cost == 0.0 && message.has_authoritative_cost()));

        let warm = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &clients,
            Some(&pricing),
        );
        assert_eq!(warm, cold);
    }

    #[test]
    #[serial_test::serial]
    fn test_unsloth_lane_prices_metered_routes_and_invalidates_on_wal_changes() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let studio_root = source_home.path().join(".unsloth/studio");
        std::fs::create_dir_all(&studio_root).unwrap();
        let db_path = studio_root.join("studio.db");

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE chat_threads (
                    id TEXT PRIMARY KEY,
                    model_id TEXT
                );
                CREATE TABLE chat_messages (
                    id TEXT PRIMARY KEY,
                    thread_id TEXT NOT NULL,
                    role TEXT NOT NULL,
                    metadata_json TEXT,
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE api_usage_events (
                    id TEXT PRIMARY KEY,
                    subject TEXT NOT NULL,
                    endpoint TEXT NOT NULL,
                    model TEXT NOT NULL,
                    status TEXT NOT NULL,
                    prompt_tokens INTEGER NOT NULL,
                    completion_tokens INTEGER NOT NULL,
                    total_tokens INTEGER NOT NULL,
                    created_at INTEGER NOT NULL
                );
                INSERT INTO chat_threads (id, model_id)
                VALUES ('thread-1', 'fixture-local-model');
                INSERT INTO chat_messages (id, thread_id, role, metadata_json, created_at)
                VALUES (
                    'message-1',
                    'thread-1',
                    'assistant',
                    '{"contextUsage":{"promptTokens":100,"completionTokens":40,"totalTokens":140,"cachedTokens":25,"modelId":"requested-model"},"responseDetails":{"responseModelId":"fixture-local-model","providerType":"openai"}}',
                    1788000000
                );
                INSERT INTO api_usage_events (
                    id, subject, endpoint, model, status,
                    prompt_tokens, completion_tokens, total_tokens, created_at
                ) VALUES (
                    'request-1', 'private-user', '/v1/chat/completions',
                    'fixture-local-model', 'completed', 8, 2, 10, 1788000100
                );
                "#,
            )
            .unwrap();
        }

        let mut litellm = HashMap::new();
        litellm.insert(
            "fixture-local-model".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(1.0),
                output_cost_per_token: Some(1.0),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let clients = ["unsloth".to_string()];

        let cold = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &clients,
            Some(&pricing),
        );
        assert_eq!(cold.len(), 2);
        assert_eq!(
            cold.iter()
                .map(|message| message.tokens.total())
                .sum::<i64>(),
            150
        );
        let chat = cold
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("unsloth:chat:message-1"))
            .unwrap();
        assert_eq!(chat.provider_id, "openai");
        assert_eq!(chat.cost, 115.0);
        assert_eq!(chat.cost_source, sessions::CostSource::Estimated);
        let api = cold
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("unsloth:api:request-1"))
            .unwrap();
        assert_eq!(api.provider_id, "local");
        assert_eq!(api.cost, 0.0);
        assert!(api.has_authoritative_cost());

        let warm = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &clients,
            Some(&pricing),
        );
        assert_eq!(warm, cold);

        let writer = rusqlite::Connection::open(&db_path).unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        writer
            .execute(
                "INSERT INTO chat_messages (id, thread_id, role, metadata_json, created_at) VALUES (?1, ?2, 'assistant', ?3, ?4)",
                rusqlite::params![
                    "message-2",
                    "thread-1",
                    r#"{"contextUsage":{"promptTokens":9,"completionTokens":1,"totalTokens":10,"modelId":"fixture-local-model"},"responseDetails":{"responseModelId":"fixture-local-model","providerType":"local"}}"#,
                    1_788_000_200_i64,
                ],
            )
            .unwrap();
        assert!(db_path.with_file_name("studio.db-wal").exists());

        let refreshed = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &clients,
            Some(&pricing),
        );
        assert_eq!(refreshed.len(), 3);
        assert_eq!(
            refreshed
                .iter()
                .map(|message| message.tokens.total())
                .sum::<i64>(),
            160
        );
        let new_local = refreshed
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("unsloth:chat:message-2"))
            .unwrap();
        assert_eq!(new_local.provider_id, "local");
        assert_eq!(new_local.cost, 0.0);
        assert!(new_local.has_authoritative_cost());
    }

    /// MiMo Code records carry an authoritative per-message cost. The micode
    /// lane must NOT reprice a record that already has a cost, even when the
    /// model has a market price that would compute a different (non-zero) value.
    /// This must hold on the first parse AND on a subsequent cache hit, since
    /// the previous bug repriced and persisted the inflated cost to the cache.
    #[test]
    #[serial_test::serial]
    fn test_micode_authoritative_cost_is_not_repriced_on_first_parse_or_cache_hit() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let micode_dir = source_home.path().join(".local/share/mimocode");
            std::fs::create_dir_all(&micode_dir).unwrap();
            let db_path = micode_dir.join("mimocode.db");

            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE message (
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    data TEXT NOT NULL
                );",
            )
            .unwrap();
            // Authoritative cost 0.05 with 1000 input / 500 output tokens.
            let data_json = r#"{
                "role": "assistant",
                "modelID": "mimo-v2.5-pro",
                "providerID": "mimo",
                "cost": 0.05,
                "tokens": { "input": 1000, "output": 500, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
                "time": { "created": 1700000000000.0 }
            }"#;
            conn.execute(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                rusqlite::params!["msg_auth_cost", "ses_1", data_json],
            )
            .unwrap();
            drop(conn);

            // Pricing that WOULD reprice mimo-v2.5-pro to a different non-zero
            // value (1000 * 0.001 + 500 * 0.002 = 2.0) if the guard were absent.
            let mut litellm = HashMap::new();
            litellm.insert(
                "mimo-v2.5-pro".into(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(0.001),
                    output_cost_per_token: Some(0.002),
                    ..Default::default()
                },
            );
            let pricing = pricing::PricingService::new(litellm, HashMap::new());

            let first = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["micode".to_string()],
                Some(&pricing),
            );
            assert_eq!(first.len(), 1);
            assert!(
                (first[0].cost - 0.05).abs() < 1e-9,
                "authoritative cost must survive the first parse, got {}",
                first[0].cost
            );

            // Second run hits the source cache; the persisted entry must still
            // carry the authoritative cost rather than a repriced value.
            let second = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["micode".to_string()],
                Some(&pricing),
            );
            assert_eq!(second.len(), 1);
            assert!(
                (second[0].cost - 0.05).abs() < 1e-9,
                "authoritative cost must survive the cache hit, got {}",
                second[0].cost
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_micode_cross_database_dedup_prefers_explicit_zero_cost() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let micode_dir = source_home.path().join(".local/share/mimocode");
            std::fs::create_dir_all(&micode_dir).unwrap();
            let without_cost = r#"{
                "id": "shared-message",
                "role": "assistant",
                "modelID": "unknown-model",
                "providerID": "mimo",
                "tokens": { "input": 10, "output": 5 },
                "time": { "created": 1700000000000.0 }
            }"#;
            let with_zero_cost = r#"{
                "id": "shared-message",
                "role": "assistant",
                "modelID": "unknown-model",
                "providerID": "mimo",
                "cost": 0,
                "tokens": { "input": 10, "output": 5 },
                "time": { "created": 1700000000000.0 }
            }"#;
            for (name, data) in [
                ("mimocode-alpha.db", without_cost),
                ("mimocode-beta.db", with_zero_cost),
            ] {
                let db_path = micode_dir.join(name);
                let conn = rusqlite::Connection::open(db_path).unwrap();
                conn.execute_batch(
                    "CREATE TABLE message (
                        id TEXT PRIMARY KEY,
                        session_id TEXT NOT NULL,
                        data TEXT NOT NULL
                    );",
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                    rusqlite::params![name, "session", data],
                )
                .unwrap();
            }

            let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());
            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["micode".to_string()],
                Some(&pricing),
            );

            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].cost, 0.0);
            assert!(messages[0].has_authoritative_cost());
            assert!(validate_priced_messages(&messages, Some(&pricing)).is_ok());
        }
    }

    /// Claude Code rewrites a session transcript in place on resume/compact:
    /// the file keeps its path and session id but loses already-written
    /// assistant turns. Because the source cache tracks live file content, a
    /// rescan after such a rewrite used to drop those turns from history for
    /// good — and `tokens submit` feeds the leaderboard from the same
    /// recompute. See https://github.com/junhoyeo/tokscale/issues/994.
    #[test]
    #[serial_test::serial]
    fn test_claude_in_place_rewrite_preserves_previously_seen_messages() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let claude_dir = source_home.path().join(".claude/projects/myproject");
            std::fs::create_dir_all(&claude_dir).unwrap();
            let transcript = claude_dir.join("conversation.jsonl");

            let turn_one = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":7,"cache_creation_input_tokens":3}}}"#;
            let turn_two = r#"{"type":"assistant","timestamp":"2024-12-01T10:05:00.000Z","requestId":"req_002","message":{"id":"msg_002","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":60,"cache_read_input_tokens":11,"cache_creation_input_tokens":5}}}"#;
            let turn_three = r#"{"type":"assistant","timestamp":"2024-12-01T10:10:00.000Z","requestId":"req_003","message":{"id":"msg_003","model":"claude-3-5-sonnet","usage":{"input_tokens":300,"output_tokens":70,"cache_read_input_tokens":13,"cache_creation_input_tokens":17}}}"#;

            std::fs::write(
                &transcript,
                format!("{turn_one}\n{turn_two}\n{turn_three}\n"),
            )
            .unwrap();

            let before = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(before.len(), 3, "cold scan must see all three turns");
            let before_output: i64 = before.iter().map(|m| m.tokens.output).sum();
            let before_cache_read: i64 = before.iter().map(|m| m.tokens.cache_read).sum();
            let before_cache_write: i64 = before.iter().map(|m| m.tokens.cache_write).sum();
            assert_eq!(before_output, 180);

            // The rewrite: same path, same session, two assistant turns gone.
            std::fs::write(&transcript, format!("{turn_three}\n")).unwrap();

            let after = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            );

            assert_eq!(
                after.len(),
                3,
                "an in-place rewrite must not retire messages the cache already observed"
            );
            assert_eq!(
                after.iter().map(|m| m.tokens.output).sum::<i64>(),
                before_output
            );
            assert_eq!(
                after.iter().map(|m| m.tokens.cache_read).sum::<i64>(),
                before_cache_read
            );
            assert_eq!(
                after.iter().map(|m| m.tokens.cache_write).sum::<i64>(),
                before_cache_write
            );

            // Retention has to survive its own round trip through the cache:
            // the rewritten entry is what the NEXT scan reads back, so a
            // union that is computed but not persisted drifts one run later.
            let third = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(
                third.len(),
                3,
                "the retained turns must be written back to the cache, not just returned once"
            );
            assert_eq!(
                third.iter().map(|m| m.tokens.output).sum::<i64>(),
                before_output
            );
        }
    }

    #[test]
    fn test_claude_cross_file_merge_preserves_provider_reported_cost() {
        let mut retained = UnifiedMessage::new_with_dedup(
            "claude",
            "claude-3-5-haiku",
            "bedrock",
            "retained-session",
            1_733_050_000_000,
            TokenBreakdown {
                input: 500,
                output: 60,
                ..Default::default()
            },
            9.0,
            Some("msg_shared:req_shared".to_string()),
        );
        retained.mark_provider_reported_cost();
        let live = UnifiedMessage::new_with_dedup(
            "claude",
            "claude-3-5-sonnet",
            "anthropic",
            "live-session",
            1_733_050_001_000,
            TokenBreakdown {
                input: 200,
                output: 999,
                ..Default::default()
            },
            0.0,
            Some("msg_shared:req_shared".to_string()),
        );
        let mut retained_flag = true;

        let mut litellm = HashMap::new();
        litellm.insert(
            "claude-3-5-sonnet".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        merge_claude_cross_file_duplicate(
            &mut retained,
            &mut retained_flag,
            live,
            false,
            Some(&pricing),
        );

        assert!(!retained_flag);
        assert_eq!(retained.model_id, "claude-3-5-sonnet");
        assert_eq!(retained.provider_id, "anthropic");
        assert_eq!(retained.session_id, "live-session");
        assert_eq!(retained.tokens.input, 500);
        assert_eq!(retained.tokens.output, 999);
        assert_eq!(retained.cost, 9.0);
        assert_eq!(retained.cost_source, sessions::CostSource::ProviderReported);
    }

    /// Drive a retained/live collision through cold parse, compaction,
    /// cross-file replay, and a warm cache hit.
    ///
    /// The retained copy is seeded into cache from a transcript that is then
    /// rewritten empty; the live copy arrives in a second transcript named by
    /// the caller, so file order cannot quietly become the tiebreaker. Both
    /// copies describe the same response, one observed mid-stream and one
    /// completed, and they lead on different token fields — so any resolution
    /// that keeps one whole message under-reports the other field.
    ///
    /// Every direction reconciles to the same row: input 500, output 999,
    /// attributed to the live observation's Sonnet metadata and repriced from
    /// the merged tokens. That is what makes the two directions comparable —
    /// which side happened to be retained must not change the result.
    fn assert_claude_retained_live_merge(
        retained_record: &str,
        live_record: &str,
        live_file_name: &str,
    ) {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        let claude_dir = client_scan_root(source_home.path(), ClientId::Claude).join("myproject");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let retained_path = claude_dir.join("mmm-retained.jsonl");

        let mut litellm = HashMap::new();
        litellm.insert(
            "claude-3-5-sonnet".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        litellm.insert(
            "claude-3-5-haiku".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.0001),
                output_cost_per_token: Some(0.0002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        std::fs::write(&retained_path, format!("{retained_record}\n")).unwrap();
        let seeded = parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["claude".to_string()],
            Some(&pricing),
            false,
            &scanner::ScannerSettings::default(),
        );
        assert_eq!(seeded.len(), 1, "cold scan must seed retained history");

        // Claude rewrites the first transcript, and the same response shows up
        // in a fork/resume transcript that is still on disk.
        std::fs::write(&retained_path, "").unwrap();
        std::fs::write(claude_dir.join(live_file_name), format!("{live_record}\n")).unwrap();

        let assert_merged = |messages: &[UnifiedMessage]| {
            assert_eq!(
                messages.len(),
                1,
                "the shared response must be counted once"
            );
            let merged = &messages[0];
            assert_eq!(merged.tokens.input, 500, "take the larger input");
            assert_eq!(merged.tokens.output, 999, "take the completed output");
            assert_eq!(merged.model_id, "claude-3-5-sonnet");
            assert_eq!(merged.provider_id, "anthropic");
            assert_eq!(merged.session_id, live_file_name.trim_end_matches(".jsonl"));
            assert_eq!(merged.workspace_key.as_deref(), Some("myproject"));
            assert_eq!(merged.workspace_label.as_deref(), Some("myproject"));
            assert_eq!(
                merged.inference_speed,
                crate::speed::InferenceSpeed::claude(Some("fast")),
                "the completed observation's speed survives a partial replay"
            );
            assert_eq!(merged.cost_source, sessions::CostSource::Estimated);
            assert!(
                (merged.cost - 2.498).abs() < 1e-9,
                "Sonnet price must be recomputed from merged tokens; got {}",
                merged.cost
            );
        };

        let merged = parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["claude".to_string()],
            Some(&pricing),
            false,
            &scanner::ScannerSettings::default(),
        );
        assert_merged(&merged);

        let warm = parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["claude".to_string()],
            Some(&pricing),
            false,
            &scanner::ScannerSettings::default(),
        );
        assert_merged(&warm);
    }

    /// A partial observed before the transcript recorded the model the turn
    /// billed against. Used as the retained copy, its stale Haiku attribution
    /// must not outlive the live observation.
    const CLAUDE_MERGE_PARTIAL_STALE_MODEL: &str = r#"{"type":"assistant","timestamp":"2024-12-01T10:05:00.000Z","requestId":"req_shared","provider":"bedrock","message":{"id":"msg_shared","model":"claude-3-5-haiku","provider":"bedrock","usage":{"input_tokens":500,"output_tokens":60}}}"#;
    /// The same partial, already carrying the model the completed copy names.
    /// Used as the live copy, where model attribution is not what is under
    /// test and a divergence would only restate the pair above.
    const CLAUDE_MERGE_PARTIAL: &str = r#"{"type":"assistant","timestamp":"2024-12-01T10:05:00.000Z","requestId":"req_shared","provider":"anthropic","message":{"id":"msg_shared","model":"claude-3-5-sonnet","provider":"anthropic","usage":{"input_tokens":500,"output_tokens":60}}}"#;
    /// The completed observation of that same response.
    const CLAUDE_MERGE_COMPLETED: &str = r#"{"type":"assistant","timestamp":"2024-12-01T10:05:01.000Z","requestId":"req_shared","provider":"anthropic","message":{"id":"msg_shared","model":"claude-3-5-sonnet","provider":"anthropic","usage":{"input_tokens":200,"output_tokens":999,"speed":"fast"}}}"#;

    #[test]
    #[serial_test::serial]
    fn test_claude_retained_partial_merges_completed_live_that_sorts_later() {
        assert_claude_retained_live_merge(
            CLAUDE_MERGE_PARTIAL_STALE_MODEL,
            CLAUDE_MERGE_COMPLETED,
            "zzz-live.jsonl",
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_claude_retained_partial_merges_completed_live_that_sorts_earlier() {
        assert_claude_retained_live_merge(
            CLAUDE_MERGE_PARTIAL_STALE_MODEL,
            CLAUDE_MERGE_COMPLETED,
            "aaa-live.jsonl",
        );
    }

    /// The mirror direction: the *retained* copy is the completed observation
    /// and the live transcript carries only the partial. Completeness has to
    /// be monotonic here too — a merge that keeps whichever copy is live, or
    /// whichever file sorts first, discards the completed output that only the
    /// retained copy still holds.
    #[test]
    #[serial_test::serial]
    fn test_claude_retained_completed_merges_live_partial_that_sorts_later() {
        assert_claude_retained_live_merge(
            CLAUDE_MERGE_COMPLETED,
            CLAUDE_MERGE_PARTIAL,
            "zzz-live.jsonl",
        );
    }

    /// Mirror direction, opposite file order.
    #[test]
    #[serial_test::serial]
    fn test_claude_retained_completed_merges_live_partial_that_sorts_earlier() {
        assert_claude_retained_live_merge(
            CLAUDE_MERGE_COMPLETED,
            CLAUDE_MERGE_PARTIAL,
            "aaa-live.jsonl",
        );
    }

    /// A cache entry written before retention provenance existed carries the
    /// retained turns but no record of *which* rows they are. Reading such an
    /// entry as if every row were live lets the stale, path-first copy of a
    /// response outrank the completed live replay of the same response — and
    /// the model attribution rides along with it, so the priced cost goes
    /// stale too. Every existing user upgrades with a populated cache, so the
    /// first warm scan after the upgrade has to rebuild that provenance.
    ///
    /// #1011: a pre-#1037 cache entry carries a `ceil(chars/4)` estimate that
    /// the API-reported `input_tokens` of the next turn already counted. The
    /// parser stopped minting those in #1037, but that alone does not clean an
    /// entry already on disk — the reporter measured an upgrade changing
    /// nothing, and asked for a migration.
    ///
    /// No migration is needed, and this pins why. Every such entry predates
    /// retention provenance (#1037 merged 2026-08-06, #1085 on 2026-08-11), so
    /// it is markerless, and `needs_retention_provenance_migration` already
    /// routes markerless Claude entries through a full re-parse. The estimate
    /// is re-derived away as a side effect of a mechanism built for something
    /// else.
    ///
    /// The fixture is arranged so a fix that merely *kept* the cached rows
    /// would fail: the seeded estimate is a row the current parser cannot
    /// produce, so if the warm scan still reports it, the entry was served
    /// rather than rebuilt.
    #[test]
    #[serial_test::serial]
    fn test_claude_legacy_char_estimate_is_dropped_by_the_provenance_rebuild() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _env = redirect_cache_home(cache_home.path());

        let claude_dir = client_scan_root(source_home.path(), ClientId::Claude).join("myproject");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let transcript = claude_dir.join("estimate-session.jsonl");

        // One assistant turn, and a tool_result with content but no token
        // metadata — the shape Claude Code always writes, which is what made
        // the old fallback fire on every one of them.
        let assistant = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        let tool_result = r#"{"type":"user","timestamp":"2024-12-01T10:00:05.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_001","content":"0123456789012345678901234567890123456789"}]}}"#;
        std::fs::write(&transcript, format!("{assistant}\n{tool_result}\n")).unwrap();

        let scan = || {
            parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            )
        };
        let total_input =
            |messages: &[UnifiedMessage]| messages.iter().map(|m| m.tokens.input).sum::<i64>();

        let clean = scan();
        assert_eq!(
            total_input(&clean),
            100,
            "current parser must report only the API number"
        );

        // Rewrite the entry the way a pre-#1037 release left it: the estimate
        // as its own path-scoped row, and no provenance marker.
        // Exactly what `estimate_tokens_from_chars` would have produced for the
        // 40-character tool_result above.
        let estimate = 40_usize.div_ceil(4) as i64;
        {
            let mut cache = message_cache::SourceMessageCache::load();
            let mut entries: Vec<message_cache::CachedSourceEntry> = cache
                .all_entries()
                .into_iter()
                .filter(message_cache::CachedSourceEntry::is_claude_namespace)
                .collect();
            assert_eq!(entries.len(), 1, "the transcript must be cached");
            let entry = &mut entries[0];
            entry.messages.push(UnifiedMessage::new_with_dedup(
                "claude",
                "claude-3-5-sonnet",
                "anthropic",
                "estimate-session",
                1_733_047_205_000,
                TokenBreakdown {
                    input: estimate,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                },
                0.0,
                Some("claude:tool_result:estimate-session:tool_result:toolu_001".to_string()),
            ));
            entry.fallback_timestamp_indices.clear();
            cache.insert(entries.pop().unwrap());
            cache.save_if_dirty();
        }

        let poisoned = message_cache::SourceMessageCache::load()
            .all_entries()
            .into_iter()
            .filter(message_cache::CachedSourceEntry::is_claude_namespace)
            .flat_map(|entry| entry.messages)
            .map(|message| message.tokens.input)
            .sum::<i64>();
        assert_eq!(
            poisoned,
            100 + estimate,
            "the seeded cache must actually be inflated, or this test proves nothing"
        );

        let warm = scan();
        assert_eq!(
            total_input(&warm),
            100,
            "a markerless entry must be rebuilt, dropping the stale char estimate"
        );
        assert!(
            !warm.iter().any(|m| m
                .dedup_key
                .as_deref()
                .is_some_and(|k| k.contains(":tool_result:"))),
            "the phantom tool_result row must not survive the rebuild"
        );
    }

    /// The strongest statement of "not stale" is that the warm scan agrees
    /// with a cold scan of the same bytes, cost included.
    #[test]
    #[serial_test::serial]
    fn test_claude_legacy_cache_entry_rebuilds_retention_provenance() {
        use crate::RETENTION_PROVENANCE_REBUILDS;
        use std::sync::atomic::Ordering::Relaxed;

        let cache_home = tempfile::TempDir::new().unwrap();
        let cold_cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let mut env = redirect_cache_home(cache_home.path());

        {
            let claude_dir =
                client_scan_root(source_home.path(), ClientId::Claude).join("myproject");
            std::fs::create_dir_all(&claude_dir).unwrap();
            let original = claude_dir.join("aaa-original.jsonl");

            let turn_one = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;
            // The partial was observed mid-stream, before the transcript
            // recorded the model the turn actually billed against.
            let turn_two_partial = r#"{"type":"assistant","timestamp":"2024-12-01T10:05:00.000Z","requestId":"req_002","message":{"id":"msg_002","model":"claude-3-5-haiku","usage":{"input_tokens":200,"output_tokens":60}}}"#;
            let turn_two_complete = r#"{"type":"assistant","timestamp":"2024-12-01T10:05:00.000Z","requestId":"req_002","message":{"id":"msg_002","model":"claude-3-5-sonnet","usage":{"input_tokens":2000,"output_tokens":999}}}"#;

            let mut litellm = HashMap::new();
            litellm.insert(
                "claude-3-5-sonnet".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(0.000_003),
                    output_cost_per_token: Some(0.000_015),
                    ..Default::default()
                },
            );
            litellm.insert(
                "claude-3-5-haiku".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(0.000_000_8),
                    output_cost_per_token: Some(0.000_004),
                    ..Default::default()
                },
            );
            let pricing = pricing::PricingService::new(litellm, HashMap::new());

            let scan = |pricing: &pricing::PricingService| {
                let mut messages = parse_all_messages_with_pricing_with_env_strategy(
                    source_home.path().to_str().unwrap(),
                    &["claude".to_string()],
                    Some(pricing),
                    false,
                    &scanner::ScannerSettings::default(),
                );
                messages.sort_by(|left, right| left.dedup_key.cmp(&right.dedup_key));
                messages
            };
            let summary = |messages: &[UnifiedMessage]| {
                messages
                    .iter()
                    .map(|message| {
                        (
                            message.dedup_key.clone(),
                            message.model_id.clone(),
                            message.tokens.input,
                            message.tokens.output,
                            format!("{:.10}", message.cost),
                        )
                    })
                    .collect::<Vec<_>>()
            };

            std::fs::write(&original, format!("{turn_one}\n{turn_two_partial}\n")).unwrap();
            assert_eq!(scan(&pricing).len(), 2, "seed scan");

            // The session forks: the original transcript keeps only turn one,
            // and the fork replays turn two with the completed response.
            std::fs::write(&original, format!("{turn_one}\n")).unwrap();
            std::fs::write(
                claude_dir.join("zzz-fork.jsonl"),
                format!("{turn_two_complete}\n"),
            )
            .unwrap();
            assert_eq!(scan(&pricing).len(), 2, "fork scan");

            // Rewrite every Claude entry in the pre-provenance shape a release
            // before this one would have left on disk.
            let mut cache = message_cache::SourceMessageCache::load();
            let legacy: Vec<message_cache::CachedSourceEntry> = cache
                .all_entries()
                .into_iter()
                .filter(message_cache::CachedSourceEntry::is_claude_namespace)
                .collect();
            assert_eq!(legacy.len(), 2, "both transcripts must be cached");
            assert!(
                legacy
                    .iter()
                    .any(|entry| !entry.fallback_timestamp_indices.is_empty()),
                "the retaining entry must have recorded provenance before it is stripped"
            );
            for mut entry in legacy {
                entry.fallback_timestamp_indices.clear();
                cache.insert(entry);
            }
            cache.save_if_dirty();
            drop(cache);

            let rebuilds_before = RETENTION_PROVENANCE_REBUILDS.load(Relaxed);
            let warm = scan(&pricing);
            let rebuilds_after_first = RETENTION_PROVENANCE_REBUILDS.load(Relaxed);

            point_cache_home(&mut env, cold_cache_home.path());
            let cold = scan(&pricing);
            point_cache_home(&mut env, cache_home.path());

            assert_eq!(cold.len(), 2, "cold scan sees turn one and the replay");
            assert_eq!(
                summary(&warm),
                summary(&cold),
                "the first warm scan over a pre-provenance cache must agree with a cold parse"
            );
            let warm_two = warm
                .iter()
                .find(|message| message.dedup_key.as_deref() == Some("msg_002:req_002"))
                .expect("the replayed turn must survive");
            assert_eq!(warm_two.model_id, "claude-3-5-sonnet");
            assert!(warm_two.cost > 0.0, "the replayed turn must be priced");

            // The rebuild is an upgrade cost, not a per-scan one. Both entries
            // are rebuilt on the first warm scan and none on the second.
            assert_eq!(
                rebuilds_after_first - rebuilds_before,
                2,
                "both pre-provenance entries are rebuilt on the first warm scan"
            );
            let warm_again = scan(&pricing);
            assert_eq!(
                RETENTION_PROVENANCE_REBUILDS.load(Relaxed),
                rebuilds_after_first,
                "a second warm scan must not re-parse the transcripts again"
            );
            assert_eq!(
                summary(&warm_again),
                summary(&cold),
                "and it must keep reporting the rebuilt result"
            );

            let migrated = message_cache::SourceMessageCache::load();
            let claude_entries: Vec<message_cache::CachedSourceEntry> = migrated
                .all_entries()
                .into_iter()
                .filter(message_cache::CachedSourceEntry::is_claude_namespace)
                .collect();
            assert_eq!(claude_entries.len(), 2);
            assert!(
                claude_entries
                    .iter()
                    .all(|entry| !entry.needs_retention_provenance_migration()),
                "the rebuild has to be persisted, or every scan pays for it again"
            );
            let retained: HashSet<String> = claude_entries
                .iter()
                .flat_map(|entry| entry.retained_message_keys())
                .collect();
            assert_eq!(
                retained,
                HashSet::from(["msg_002:req_002".to_string()]),
                "only the turn the original transcript no longer carries is retained"
            );
        }
    }

    /// A Claude tool-result key embeds the session id, which is the
    /// transcript's file stem. A retained tool result therefore could never
    /// collapse against the same tool result replayed under a fork's filename
    /// — both would count — so retention has to leave those records behind
    /// even though it means a compaction still retires their input tokens.
    #[test]
    #[serial_test::serial]
    fn test_claude_path_scoped_tool_result_is_not_retained_across_a_rewrite() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let claude_dir = source_home.path().join(".claude/projects/myproject");
            std::fs::create_dir_all(&claude_dir).unwrap();
            let transcript = claude_dir.join("conversation.jsonl");

            let assistant_turn = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;
            let tool_result = r#"{"type":"user","timestamp":"2024-12-01T10:01:00.000Z","message":{"model":"claude-3-5-sonnet","content":[{"type":"tool_result","tool_use_id":"toolu_1","tool_output":{"input_tokens":40,"output":"result"}}]}}"#;

            std::fs::write(&transcript, format!("{assistant_turn}\n{tool_result}\n")).unwrap();
            let before = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(
                before.len(),
                2,
                "cold scan sees the turn and the tool result"
            );
            assert_eq!(before.iter().map(|m| m.tokens.input).sum::<i64>(), 140);

            // The rewrite drops both records; only the assistant turn is
            // re-added, so the tool result is a candidate for retention.
            std::fs::write(&transcript, format!("{assistant_turn}\n")).unwrap();

            let after = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(
                after.len(),
                1,
                "a path-scoped key must not be carried across the rewrite"
            );
            assert_eq!(after.iter().map(|m| m.tokens.input).sum::<i64>(), 100);
        }
    }

    /// The retention above must not resurrect a session the user deleted:
    /// `prune_missing_files` drops the entry when the file is gone, which is
    /// the behavior `d9df8c9c` (local session cleanup) depends on.
    ///
    /// The transcript is compacted first, and retention is asserted, so the
    /// deletion runs against an entry that really is holding a turn the live
    /// file no longer has. Deleting straight after a cold scan would prove
    /// nothing about retention.
    #[test]
    #[serial_test::serial]
    fn test_claude_deleted_transcript_is_not_resurrected_by_retention() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let claude_dir = source_home.path().join(".claude/projects/myproject");
            std::fs::create_dir_all(&claude_dir).unwrap();
            let transcript = claude_dir.join("conversation.jsonl");

            let turn_one = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;
            let turn_two = r#"{"type":"assistant","timestamp":"2024-12-01T10:05:00.000Z","requestId":"req_002","message":{"id":"msg_002","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":60}}}"#;

            std::fs::write(&transcript, format!("{turn_one}\n{turn_two}\n")).unwrap();
            let before = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(before.len(), 2);

            std::fs::write(&transcript, format!("{turn_two}\n")).unwrap();
            let retained = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(
                retained.len(),
                2,
                "the entry must actually be holding a retained turn before the delete"
            );

            std::fs::remove_file(&transcript).unwrap();

            let after = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &scanner::ScannerSettings::default(),
            );
            assert!(
                after.is_empty(),
                "a deleted transcript stays deleted, retained turns and all; local disk remains the source of truth"
            );
        }
    }

    fn write_kimi_repeated_status_fixture(source_home: &std::path::Path) {
        let session_dir = source_home.join(".kimi/sessions/group-1/session-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("wire.jsonl"),
            r#"{"type": "metadata", "protocol_version": "1.3"}
{"timestamp": 1770983410.0, "message": {"type": "StatusUpdate", "payload": {"token_usage": {"input_other": 10, "output": 1, "input_cache_read": 0, "input_cache_creation": 0}, "message_id": "msg-progressive"}}}
{"timestamp": 1770983420.0, "message": {"type": "StatusUpdate", "payload": {"token_usage": {"input_other": 20, "output": 2, "input_cache_read": 0, "input_cache_creation": 0}, "message_id": "msg-progressive"}}}
{"timestamp": 1770983430.0, "message": {"type": "StatusUpdate", "payload": {"token_usage": {"input_other": 5, "output": 1, "input_cache_read": 0, "input_cache_creation": 0}, "message_id": "msg-distinct"}}}
{"timestamp": 1770983440.0, "message": {"type": "StatusUpdate", "payload": {"token_usage": {"input_other": 7, "output": 1, "input_cache_read": 0, "input_cache_creation": 0}}}}
{"timestamp": 1770983450.0, "message": {"type": "StatusUpdate", "payload": {"token_usage": {"input_other": 8, "output": 1, "input_cache_read": 0, "input_cache_creation": 0}}}}"#,
        )
        .unwrap();
    }

    fn write_kimchi_fixture(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            r#"{"type":"session","id":"kimchi-session","timestamp":"2026-08-01T00:00:00.000Z","cwd":"/tmp/kimchi-project"}
{"type":"message","id":"kimchi-message","timestamp":"2026-08-01T00:00:01.000Z","message":{"role":"assistant","model":"kimi-k2.6","provider":"kimchi-dev","usage":{"input":100,"output":10,"cacheRead":5,"cacheWrite":2,"totalTokens":117}}}"#,
        )
        .unwrap();
    }
    fn write_cline_cli_fixture(path: &std::path::Path, messages: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(r#"{{"sessionId":"cline-dedup-session","messages":[{messages}]}}"#),
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn test_cline_cli_deduplicates_duplicate_records_in_cached_and_local_paths() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let duplicate = r#"{"id":"duplicate","role":"assistant","ts":1785320475705,"modelInfo":{"id":"cline-free/glm-5.2","provider":"cline-pass"},"metrics":{"inputTokens":100,"outputTokens":10}}"#;
            let distinct_a = r#"{"id":"distinct-a","role":"assistant","ts":1785320476705,"metrics":{"inputTokens":200,"outputTokens":20}}"#;
            let distinct_b = r#"{"id":"distinct-b","role":"assistant","ts":1785320477705,"metrics":{"inputTokens":300,"outputTokens":30}}"#;
            write_cline_cli_fixture(
                &source_home
                    .path()
                    .join(".cline/data/sessions/first/first.messages.json"),
                &format!("{duplicate},{distinct_a}"),
            );
            write_cline_cli_fixture(
                &source_home
                    .path()
                    .join(".cline/data/sessions/second/second.messages.json"),
                &format!("{duplicate},{distinct_b}"),
            );

            let clients = ["cline".to_string()];
            let scanner_settings = scanner::ScannerSettings::default();
            let cached = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &clients,
                None,
                false,
                &scanner_settings,
            );
            let mut cached_inputs = cached
                .iter()
                .map(|message| message.tokens.input)
                .collect::<Vec<_>>();
            cached_inputs.sort_unstable();
            assert_eq!(cached_inputs, vec![100, 200, 300]);
            let cached_again = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &clients,
                None,
                false,
                &scanner_settings,
            );
            let mut cached_again_inputs = cached_again
                .iter()
                .map(|message| message.tokens.input)
                .collect::<Vec<_>>();
            cached_again_inputs.sort_unstable();
            assert_eq!(cached_again_inputs, vec![100, 200, 300]);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_prefers_grok_unified_log() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let session_dir = source_home
                .path()
                .join(".grok/sessions/%2Ftmp%2Fproject/session-1");
            std::fs::create_dir_all(&session_dir).unwrap();
            std::fs::write(
                session_dir.join("updates.jsonl"),
                r#"{"method":"session/update","params":{"sessionId":"session-1","_meta":{"totalTokens":999,"agentTimestampMs":1700000000000}}}"#,
            )
            .unwrap();

            let logs_dir = source_home.path().join(".grok/logs");
            std::fs::create_dir_all(&logs_dir).unwrap();
            std::fs::write(
                logs_dir.join("unified.jsonl"),
                r#"{"ts":"2023-11-14T22:13:20Z","pid":7,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":60,"completion_tokens":25,"reasoning_tokens":5}}"#,
            )
            .unwrap();

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["grok".to_string()],
                None,
            );

            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].tokens.input, 40);
            assert_eq!(messages[0].tokens.cache_read, 60);
            assert_eq!(messages[0].tokens.output, 20);
            assert_eq!(messages[0].tokens.reasoning, 5);
            assert_eq!(messages[0].tokens.total(), 125);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_reprices_grok_after_legacy_model_attribution() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let session_dir = source_home
                .path()
                .join(".grok/sessions/%2Ftmp%2Fproject/session-1");
            std::fs::create_dir_all(&session_dir).unwrap();
            std::fs::write(
                session_dir.join("updates.jsonl"),
                r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-code"}},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":999,"agentTimestampMs":1700000000000}}}"#,
            )
            .unwrap();

            let logs_dir = source_home.path().join(".grok/logs");
            std::fs::create_dir_all(&logs_dir).unwrap();
            std::fs::write(
                logs_dir.join("unified.jsonl"),
                r#"{"ts":"2023-11-14T22:13:20Z","pid":7,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":60,"completion_tokens":25,"reasoning_tokens":5}}"#,
            )
            .unwrap();

            let mut litellm = HashMap::new();
            litellm.insert(
                "grok-code".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(0.001),
                    output_cost_per_token: Some(0.002),
                    ..Default::default()
                },
            );
            let pricing = pricing::PricingService::new(litellm, HashMap::new());

            let first = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["grok".to_string()],
                Some(&pricing),
                false,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(first.len(), 1);
            assert_eq!(first[0].model_id, "grok-code");
            assert!(first[0].cost > 0.0);

            let second = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["grok".to_string()],
                Some(&pricing),
                false,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(second.len(), 1);
            assert_eq!(second[0].model_id, "grok-code");
            assert!(second[0].cost > 0.0);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_keeps_conflicted_grok_scoped_model_change_unpriced_cold_and_warm() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let logs_dir = source_home.path().join(".grok/logs");
            std::fs::create_dir_all(&logs_dir).unwrap();
            std::fs::write(
                logs_dir.join("unified.jsonl"),
                r#"{"ts":"2026-07-31T00:00:01Z","pid":19,"msg":"subagent spawn credentials","ctx":{"subagent_id":"child","effective_model":"grok-4.8"}}
{"ts":"2026-07-31T00:00:02Z","pid":19,"sid":"child","msg":"model changed","ctx":{"model":"grok-code"}}
{"ts":"2026-07-31T00:00:03Z","pid":19,"msg":"subagent failed","ctx":{"subagent_id":"child","effective_model":"grok-4.9"}}
{"ts":"2026-07-31T00:00:04Z","pid":19,"sid":"child","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":60,"completion_tokens":25,"reasoning_tokens":5}}"#,
            )
            .unwrap();

            let mut litellm = HashMap::new();
            litellm.insert(
                "grok-code".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(0.001),
                    output_cost_per_token: Some(0.002),
                    ..Default::default()
                },
            );
            let pricing = pricing::PricingService::new(litellm, HashMap::new());

            for scan in ["cold", "warm"] {
                let messages = parse_all_messages_with_pricing_with_env_strategy(
                    source_home.path().to_str().unwrap(),
                    &["grok".to_string()],
                    Some(&pricing),
                    false,
                    &scanner::ScannerSettings::default(),
                );
                assert_eq!(messages.len(), 1, "{scan} scan message count");
                assert_eq!(messages[0].model_id, "grok-unknown", "{scan} scan");
                assert!(messages[0].model_attribution_conflicted, "{scan} scan");
                assert_eq!(messages[0].cost, 0.0, "{scan} scan");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_grok_three_sources_cold_and_warm_parity() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let backup_root = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        let usage_json = r#"{"sessionId":"sess-e2e","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":950,"outputTokens":100,"cachedReadTokens":150,"reasoningTokens":20,"totalTokens":1050,"modelCalls":4,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:05Z","turnId":"t-covered","inputTokens":350,"outputTokens":40,"cachedReadTokens":50,"reasoningTokens":10,"totalTokens":390,"modelCalls":2,"primaryModelId":"grok-4.7"},{"turnNumber":2,"endedAt":"2026-12-04T13:05:00Z","turnId":"t-remainder","inputTokens":600,"outputTokens":60,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":660,"modelCalls":2,"primaryModelId":"grok-4.7"}]}"#;

        let ah_dir = source_home
            .path()
            .join(".grok/agent-host/sessions/sess-e2e");
        std::fs::create_dir_all(&ah_dir).unwrap();
        std::fs::write(ah_dir.join("usage.json"), usage_json).unwrap();

        // Copied usage.json mirror under extraScanPaths must dedup rather than double-count.
        let backup_ah_dir = backup_root.path().join("agent-host/sessions/sess-e2e");
        std::fs::create_dir_all(&backup_ah_dir).unwrap();
        std::fs::write(backup_ah_dir.join("usage.json"), usage_json).unwrap();

        let legacy_dir = source_home
            .path()
            .join(".grok/sessions/%2Ftmp%2Fproject/sess-e2e");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("updates.jsonl"),
            r#"{"method":"session/update","params":{"sessionId":"sess-e2e","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":350,"outputTokens":40,"cachedReadTokens":50,"reasoningTokens":10,"totalTokens":390,"modelCalls":2}},"_meta":{"agentTimestampMs":1796389208000,"modelId":"grok-4.7"}}}"#,
        )
        .unwrap();

        let logs_dir = source_home.path().join(".grok/logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::write(
            logs_dir.join("unified.jsonl"),
            concat!(
                r#"{"ts":"2026-12-04T13:00:01Z","pid":11,"sid":"sess-e2e","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":120,"cached_prompt_tokens":20,"completion_tokens":14,"reasoning_tokens":4}}"#,
                "\n",
                r#"{"ts":"2026-12-04T13:00:03Z","pid":11,"sid":"sess-e2e","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":230,"cached_prompt_tokens":30,"completion_tokens":26,"reasoning_tokens":6}}"#,
            ),
        )
        .unwrap();

        let mut litellm = HashMap::new();
        litellm.insert(
            "grok-4.7".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.000002),
                output_cost_per_token: Some(0.00001),
                cache_read_input_token_cost: Some(0.0000005),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let scanner_settings: scanner::ScannerSettings =
            serde_json::from_value(serde_json::json!({
                "extraScanPaths": { "grok": [backup_root.path()] }
            }))
            .unwrap();

        let assert_priced = |msgs: &[sessions::UnifiedMessage], label: &str| {
            assert_eq!(msgs.len(), 3, "{label}: {msgs:?}");
            assert_eq!(
                msgs.iter().map(|m| m.tokens.total()).sum::<i64>(),
                1_050,
                "{label}"
            );
            assert_eq!(
                msgs.iter().map(|m| m.message_count).sum::<i32>(),
                2,
                "{label}"
            );
            assert!(
                msgs.iter()
                    .all(|m| m.model_id == "grok-4.7" && m.cost > 0.0),
                "{label}: {msgs:?}"
            );
        };

        for label in ["cold", "warm"] {
            let msgs = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["grok".to_string()],
                Some(&pricing),
                false,
                &scanner_settings,
            );
            assert_priced(&msgs, label);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_grok_uses_only_the_newest_agent_host_snapshot_cold_and_warm() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let backup_root = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        let write_usage = |dir: std::path::PathBuf, body: &str| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("usage.json"), body).unwrap();
        };

        // Live snapshots: s1 finished t1 (110 tokens); s2 has two finished turns (330 tokens).
        write_usage(
            source_home.path().join(".grok/agent-host/sessions/s1"),
            r#"{"sessionId":"s1","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"startedAt":"2026-12-04T13:00:00Z","endedAt":"2026-12-04T13:05:00Z","turnId":"t1","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
        );
        write_usage(
            source_home.path().join(".grok/agent-host/sessions/s2"),
            r#"{"sessionId":"s2","updatedAt":"2026-12-04T14:02:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T14:00:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},{"turnId":"t2","endedAt":"2026-12-04T14:02:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"primaryModelId":"grok-4.7"}]}"#,
        );
        // s3: backup has a newer explicit `updatedAt` with attributed model (same tokens & turn clock).
        write_usage(
            source_home.path().join(".grok/agent-host/sessions/s3"),
            r#"{"sessionId":"s3","updatedAt":"2026-12-04T15:01:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T15:00:00Z","inputTokens":100,"totalTokens":100,"modelCalls":1}]}"#,
        );
        write_usage(
            backup_root.path().join("agent-host/sessions/s3"),
            r#"{"sessionId":"s3","updatedAt":"2026-12-04T15:02:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T15:00:00Z","inputTokens":100,"totalTokens":100,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
        );

        // Older backups of s1 (in-progress startedAt turn) and s2 (session-gap before t2 landed).
        write_usage(
            backup_root.path().join("agent-host/sessions/s1"),
            r#"{"sessionId":"s1","updatedAt":"2026-12-04T13:02:00Z","session":{"inputTokens":36,"outputTokens":4,"totalTokens":40,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"startedAt":"2026-12-04T13:00:00Z","turnId":"t1","inputTokens":36,"outputTokens":4,"totalTokens":40,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
        );
        write_usage(
            backup_root.path().join("agent-host/sessions/s2"),
            r#"{"sessionId":"s2","updatedAt":"2026-12-04T14:01:30Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T14:00:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
        );

        let scanner_settings: scanner::ScannerSettings =
            serde_json::from_value(serde_json::json!({
                "extraScanPaths": { "grok": [backup_root.path()] }
            }))
            .unwrap();

        for label in ["cold", "warm"] {
            let msgs = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["grok".to_string()],
                None,
                false,
                &scanner_settings,
            );
            assert_eq!(msgs.len(), 4, "{label}: {msgs:?}");
            assert_eq!(
                msgs.iter().map(|m| m.tokens.total()).sum::<i64>(),
                540,
                "{label}"
            );
            assert_eq!(
                msgs.iter().map(|m| m.message_count).sum::<i32>(),
                4,
                "{label}"
            );
            let s3 = msgs.iter().find(|m| m.session_id == "s3").unwrap();
            assert_eq!(s3.model_id, "grok-4.7", "{label}: newer snapshot must win");
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_grok_skips_legacy_usage_json_cold_and_warm() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let backup_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        let legacy_dir = source_home
            .path()
            .join(".grok/sessions/%2Ftmp%2Fproject/sess-legacy");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("summary.json"),
            r#"{"current_model_id":"grok-4.6","updated_at":"2026-09-10T12:10:00Z"}"#,
        )
        .unwrap();
        std::fs::write(
            legacy_dir.join("updates.jsonl"),
            r#"{"method":"session/update","params":{"sessionId":"sess-legacy","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":200,"outputTokens":20,"cachedReadTokens":40,"reasoningTokens":4,"totalTokens":220,"modelCalls":2}},"_meta":{"agentTimestampMs":1789041660000,"modelId":"grok-4.6"}}}"#,
        )
        .unwrap();
        // Legacy companion usage.json with divergent totals and -build model must be ignored.
        std::fs::write(
            legacy_dir.join("usage.json"),
            r#"{"sessionId":"sess-legacy","updatedAt":"2026-09-10T12:03:00Z","session":{"inputTokens":800,"outputTokens":80,"totalTokens":880,"primaryModelId":"grok-4.6-build"},"turns":[{"turnNumber":1,"endedAt":"2026-09-10T12:02:00Z","inputTokens":800,"outputTokens":80,"totalTokens":880,"primaryModelId":"grok-4.6-build"}]}"#,
        )
        .unwrap();

        // Real Grok 2.x agent-host session, mirrored in backup_home.
        let ah_usage_json = r#"{"sessionId":"sess-ah","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":400,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":440,"modelCalls":2,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:05:00Z","turnId":"ah-t1","inputTokens":400,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":440,"modelCalls":2,"primaryModelId":"grok-4.7"}]}"#;
        let ah_dir = source_home.path().join(".grok/agent-host/sessions/sess-ah");
        std::fs::create_dir_all(&ah_dir).unwrap();
        std::fs::write(
            ah_dir.join("meta.json"),
            r#"{"workspacePaths":["/tmp/project-ah"]}"#,
        )
        .unwrap();
        std::fs::write(ah_dir.join("grok-session-model"), "grok-4.7\n").unwrap();
        std::fs::write(ah_dir.join("usage.json"), ah_usage_json).unwrap();

        let backup_ah_dir = backup_home.path().join("agent-host/sessions/sess-ah");
        std::fs::create_dir_all(&backup_ah_dir).unwrap();
        std::fs::write(backup_ah_dir.join("usage.json"), ah_usage_json).unwrap();

        let scanner_settings: scanner::ScannerSettings =
            serde_json::from_value(serde_json::json!({
                "extraScanPaths": { "grok": [backup_home.path()] }
            }))
            .unwrap();

        for label in ["cold", "warm"] {
            let msgs = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["grok".to_string()],
                None,
                false,
                &scanner_settings,
            );
            assert_eq!(msgs.len(), 2, "{label}: {msgs:?}");
            assert_eq!(
                msgs.iter().map(|m| m.tokens.total()).sum::<i64>(),
                660,
                "{label}"
            );
            assert!(
                msgs.iter().all(|m| !m.model_id.ends_with("-build")),
                "{label}: unexpected -build model: {msgs:?}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_grok_deduplicates_mirrored_unified_and_legacy_copies() {
        let unified_line = concat!(
            r#"{"ts":"2026-12-04T13:04:59Z","pid":7,"sid":"s-mirror","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":10}}"#,
            "\n"
        );
        let usage_json = r#"{"sessionId":"s-mirror","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#;
        let legacy_partial_line = concat!(
            r#"{"method":"session/update","params":{"sessionId":"s-legacy","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110}},"_meta":{"eventId":"ev1","agentTimestampMs":1796392799000,"modelId":"grok-4.7"}}}"#,
            "\n"
        );
        let legacy_full_line = concat!(
            r#"{"method":"session/update","params":{"sessionId":"s-legacy","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":200,"outputTokens":20,"totalTokens":220}},"_meta":{"eventId":"ev1","agentTimestampMs":1796392800000,"modelId":"grok-4.7"}}}"#,
            "\n"
        );

        for primary_has_partial in [false, true] {
            let cache_home = tempfile::TempDir::new().unwrap();
            let source_home = tempfile::TempDir::new().unwrap();
            let backup_root = tempfile::TempDir::new().unwrap();
            let _cache_env = redirect_cache_home(cache_home.path());

            let (primary_legacy, backup_legacy) = if primary_has_partial {
                (legacy_partial_line, legacy_full_line)
            } else {
                (legacy_full_line, legacy_partial_line)
            };

            for (root, legacy_line) in [
                (source_home.path().join(".grok"), primary_legacy),
                (backup_root.path().to_path_buf(), backup_legacy),
            ] {
                std::fs::create_dir_all(root.join("logs")).unwrap();
                std::fs::create_dir_all(root.join("agent-host/sessions/s-mirror")).unwrap();
                std::fs::create_dir_all(root.join("sessions/%2Ftmp%2Fproj/s-legacy")).unwrap();
                std::fs::write(root.join("logs/unified.jsonl"), unified_line).unwrap();
                std::fs::write(
                    root.join("agent-host/sessions/s-mirror/usage.json"),
                    usage_json,
                )
                .unwrap();
                std::fs::write(
                    root.join("sessions/%2Ftmp%2Fproj/s-legacy/updates.jsonl"),
                    legacy_line,
                )
                .unwrap();
            }

            let scanner_settings: scanner::ScannerSettings =
                serde_json::from_value(serde_json::json!({
                    "extraScanPaths": { "grok": [backup_root.path()] }
                }))
                .unwrap();
            for label in ["cold", "warm"] {
                let msgs = parse_all_messages_with_pricing_with_env_strategy(
                    source_home.path().to_str().unwrap(),
                    &["grok".to_string()],
                    None,
                    false,
                    &scanner_settings,
                );
                assert_eq!(msgs.len(), 2, "{label}: {msgs:?}");
                assert_eq!(
                    msgs.iter().map(|m| m.tokens.total()).sum::<i64>(),
                    330,
                    "{label}"
                );
                assert_eq!(
                    msgs.iter().map(|m| m.message_count).sum::<i32>(),
                    2,
                    "{label}"
                );
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_kimi_deduplicates_repeated_status_updates() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            write_kimi_repeated_status_fixture(source_home.path());

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["kimi".to_string()],
                None,
            );

            assert_eq!(messages.len(), 4);
            assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 40);
            assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 5);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_kimchi_deduplicates_same_message_across_scan_roots() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        let default_path = source_home
            .path()
            .join(".config/kimchi/harness/sessions/workspace/session.jsonl");
        let extra_path = source_home
            .path()
            .join("kimchi-extra/workspace/session.jsonl");
        write_kimchi_fixture(&default_path);
        write_kimchi_fixture(&extra_path);

        let mut extra_scan_paths = std::collections::BTreeMap::new();
        extra_scan_paths.insert(
            "kimchi".to_string(),
            vec![source_home.path().join("kimchi-extra")],
        );
        let scanner_settings = scanner::ScannerSettings {
            extra_scan_paths,
            ..Default::default()
        };

        let messages = parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["kimchi".to_string()],
            None,
            false,
            &scanner_settings,
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("kimchi:kimchi-session:kimchi-message")
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_includes_micode_and_fx() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        let micode_dir = source_home.path().join(".local/share/mimocode");
        std::fs::create_dir_all(&micode_dir).unwrap();
        {
            let conn = rusqlite::Connection::open(micode_dir.join("mimocode.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE message (
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    data TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    "row-1",
                    "micode-session",
                    r#"{"id":"micode-msg-1","role":"assistant","modelID":"mimo-vl-8b","providerID":"xiaomi","cost":0.05,"tokens":{"input":1000,"output":200,"cache":{"read":0,"write":0}},"time":{"created":1780000000000}}"#
                ],
            )
            .unwrap();
        }

        let fx_session = source_home.path().join(".fx/sessions/sess-1");
        std::fs::create_dir_all(&fx_session).unwrap();
        std::fs::write(
            fx_session.join("session.json"),
            r#"{"workspace_root":"/Users/alice/repo","updated_at_ms":1780000000000}"#,
        )
        .unwrap();
        std::fs::write(
            fx_session.join("usage-v2.json"),
            r#"{"schema_version":1,"session_id":"sess-1","snapshot":{"schema_version":2,"total_cost":0.01,"request_count":2,"models":[{"model":"zai/glm-5.2","total_cost":0.01,"input_tokens":1539,"output_tokens":441,"cache_read_tokens":1069,"cache_write_tokens":7,"reasoning_tokens":3,"request_count":2}]}}"#,
        )
        .unwrap();

        let messages = parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["micode".to_string(), "fx".to_string()],
            None,
            false,
            &scanner::ScannerSettings::default(),
        );

        let micode = messages
            .iter()
            .filter(|msg| msg.client == "micode")
            .collect::<Vec<_>>();
        assert_eq!(
            micode.len(),
            1,
            "MiMo Code assistant row must reach the scan, got {:?}",
            messages.iter().map(|m| &m.client).collect::<Vec<_>>()
        );
        assert_eq!(micode[0].tokens.input, 1000);
        assert_eq!(micode[0].tokens.output, 200);

        let fx = messages
            .iter()
            .filter(|msg| msg.client == "fx")
            .collect::<Vec<_>>();
        assert_eq!(
            fx.len(),
            1,
            "fx per-model row must reach the scan, got {:?}",
            messages.iter().map(|m| &m.client).collect::<Vec<_>>()
        );
        assert_eq!(fx[0].tokens.input, 1539);
        assert_eq!(fx[0].tokens.output, 441);
        assert_eq!(fx[0].workspace_key.as_deref(), Some("/Users/alice/repo"));
        assert_eq!(fx[0].message_count, 2);
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_includes_opencodereview() {
        // Regression: opencodereview declares submit_default, and
        // parse_local_clients has always parsed it, so `tokens report`
        // showed the usage. But the submit path
        // (parse_all_messages_with_pricing_with_env_strategy) had no
        // opencodereview block at all, so none of that usage was ever
        // uploaded. Pin the submit path specifically — a green
        // parse_local_clients test cannot catch this.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let session_dir = source_home
                .path()
                .join(".opencodereview/sessions/-home-user-project");
            std::fs::create_dir_all(&session_dir).unwrap();
            std::fs::write(
                session_dir.join("session-1.jsonl"),
                r#"{"type":"session_start","sessionId":"session-1","timestamp":"2026-01-15T10:00:00Z","cwd":"/home/user/project","model":"claude-sonnet-4-20250514"}
{"type":"llm_response","sessionId":"session-1","timestamp":"2026-01-15T10:00:05Z","model":"claude-sonnet-4-20250514","duration_ms":1500,"usage":{"prompt_tokens":1000,"completion_tokens":200,"cache_read_tokens":500,"cache_write_tokens":100}}
{"type":"llm_response","sessionId":"session-1","timestamp":"2026-01-15T10:01:00Z","model":"gpt-4o","duration_ms":900,"usage":{"prompt_tokens":300,"completion_tokens":50,"cache_read_tokens":0,"cache_write_tokens":0}}"#,
            )
            .unwrap();

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencodereview".to_string()],
                None,
            );

            assert_eq!(messages.len(), 2);
            assert!(messages.iter().all(|m| m.client == "opencodereview"));
            assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 1300);
            assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 250);
            assert_eq!(
                messages.iter().map(|m| m.tokens.cache_read).sum::<i64>(),
                500
            );
            assert_eq!(
                messages.iter().map(|m| m.tokens.cache_write).sum::<i64>(),
                100
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_source_cache_refreshes_stale_date_on_cache_hit() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let message_dir = source_home
                .path()
                .join(".local/share/opencode/storage/message/project-1");
            std::fs::create_dir_all(&message_dir).unwrap();
            let path = message_dir.join("msg_001.json");
            std::fs::write(
                &path,
                r#"{"id":"msg-1","sessionID":"session-1","role":"assistant","modelID":"accounts/fireworks/models/deepseek-v3-0324","providerID":"fireworks","cost":0,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1733011200000}}"#,
            )
            .unwrap();

            let fingerprint = message_cache::SourceFingerprint::from_path(&path).unwrap();
            let mut stale_message = UnifiedMessage::new(
                "opencode",
                "accounts/fireworks/models/deepseek-v3-0324",
                "fireworks",
                "session-1",
                1_733_011_200_000,
                TokenBreakdown {
                    input: 10,
                    output: 5,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                },
                0.0,
            );
            stale_message.date = "1900-01-01".to_string();

            let mut cache = message_cache::SourceMessageCache::default();
            cache.insert(message_cache::CachedSourceEntry::new(
                message_cache::CacheIdentity::for_client(ClientId::OpenCode),
                &path,
                fingerprint,
                vec![stale_message],
                Vec::new(),
                None,
            ));
            cache.save_if_dirty();

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );

            assert_eq!(messages.len(), 1);
            assert_ne!(messages[0].date, "1900-01-01");
            assert_eq!(
                messages[0].date,
                UnifiedMessage::new(
                    "opencode",
                    "accounts/fireworks/models/deepseek-v3-0324",
                    "fireworks",
                    "session-1",
                    1_733_011_200_000,
                    TokenBreakdown {
                        input: 10,
                        output: 5,
                        cache_read: 0,
                        cache_write: 0,
                        reasoning: 0,
                    },
                    0.0,
                )
                .date
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_claude_warm_cache_removes_synthetic_placeholder_before_submit_validation() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let claude_dir = client_scan_root(source_home.path(), ClientId::Claude).join("demo");
            std::fs::create_dir_all(&claude_dir).unwrap();
            let transcript = claude_dir.join("session.jsonl");
            std::fs::write(
                &transcript,
                r#"{"type":"assistant","timestamp":"2026-06-24T01:00:00.000Z","requestId":"req_live","message":{"id":"live","model":"claude-3-5-sonnet","usage":{"input_tokens":1,"output_tokens":1}}}"#,
            )
            .unwrap();

            let identity = message_cache::CacheIdentity::for_client(ClientId::Claude);
            let fingerprint = message_cache::SourceFingerprint::from_claude_code_path_with_home(
                &transcript,
                Some(source_home.path()),
            )
            .unwrap();
            let retained = UnifiedMessage::new_with_dedup(
                "claude",
                "claude-3-5-sonnet",
                "anthropic",
                "session",
                1_782_259_200_000,
                TokenBreakdown {
                    input: 10,
                    output: 5,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                },
                0.0,
                Some("old:req_old".to_string()),
            );
            let poisoned = UnifiedMessage::new_with_dedup(
                "claude",
                "<synthetic>",
                "unknown",
                "session",
                1_782_259_201_000,
                TokenBreakdown {
                    input: 100,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                },
                0.0,
                Some("claude:tool_result:session:tool_result:toolu_1".to_string()),
            );
            let mut cache = message_cache::SourceMessageCache::default();
            // Seeded the way a scan writes it: `old:req_old` is history the
            // live transcript no longer carries, and the entry records that.
            // An entry without the provenance is a pre-upgrade one and gets
            // rebuilt from the live bytes instead of served warm, which is a
            // different path than this test is about.
            cache.insert(
                message_cache::CachedSourceEntry::new_with_retained_message_keys(
                    identity,
                    &transcript,
                    fingerprint,
                    vec![retained, poisoned],
                    &HashSet::from(["old:req_old".to_string()]),
                ),
            );
            cache.save_if_dirty();

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
            );

            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].model_id, "claude-3-5-sonnet");
            assert_eq!(messages[0].tokens.input, 10);

            let repaired = message_cache::SourceMessageCache::load();
            let cached = repaired
                .get(identity, &transcript)
                .expect("the retained Claude cache entry should remain");
            assert_eq!(cached.messages.len(), 1);
            assert_eq!(cached.messages[0].dedup_key.as_deref(), Some("old:req_old"));
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn test_empty_parse_results_are_not_cached_for_optional_file_sources() {
        use std::os::unix::fs::PermissionsExt;

        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let message_dir = source_home
                .path()
                .join(".local/share/opencode/storage/message/project-1");
            std::fs::create_dir_all(&message_dir).unwrap();
            let path = message_dir.join("msg_001.json");
            std::fs::write(
                &path,
                r#"{"id":"msg-1","sessionID":"session-1","role":"assistant","modelID":"accounts/fireworks/models/deepseek-v3-0324","providerID":"fireworks","cost":0,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1733011200000}}"#,
            )
            .unwrap();

            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o000);
            std::fs::set_permissions(&path, permissions).unwrap();

            let first_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );
            assert!(first_messages.is_empty());

            let cache = message_cache::SourceMessageCache::load();
            assert!(cache
                .get(
                    message_cache::CacheIdentity::for_client(ClientId::OpenCode),
                    &path,
                )
                .is_none());

            let mut readable_permissions = std::fs::metadata(&path).unwrap().permissions();
            readable_permissions.set_mode(0o644);
            std::fs::set_permissions(&path, readable_permissions).unwrap();

            let second_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );
            assert_eq!(second_messages.len(), 1);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_empty_cache_hits_are_reparsed_for_optional_file_sources() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let message_dir =
                client_scan_root(source_home.path(), ClientId::OpenCode).join("project-1");
            std::fs::create_dir_all(&message_dir).unwrap();
            let path = message_dir.join("msg_001.json");
            std::fs::write(
                &path,
                r#"{"id":"msg-1","sessionID":"session-1","role":"assistant","modelID":"accounts/fireworks/models/deepseek-v3-0324","providerID":"fireworks","cost":0,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1733011200000}}"#,
            )
            .unwrap();

            let fingerprint = message_cache::SourceFingerprint::from_path(&path).unwrap();
            let mut cache = message_cache::SourceMessageCache::default();
            cache.insert(message_cache::CachedSourceEntry::new(
                message_cache::CacheIdentity::for_client(ClientId::OpenCode),
                &path,
                fingerprint,
                Vec::new(),
                Vec::new(),
                None,
            ));
            cache.save_if_dirty();

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );
            assert_eq!(messages.len(), 1);

            let loaded = message_cache::SourceMessageCache::load();
            let repaired_entry = loaded
                .get(
                    message_cache::CacheIdentity::for_client(ClientId::OpenCode),
                    &path,
                )
                .unwrap();
            assert_eq!(repaired_entry.messages.len(), 1);
        }
    }

    /// Build a `message` table with the columns a modern OpenCode database has.
    fn create_timed_opencode_db(db_path: &std::path::Path) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(
            // `session.time_updated` matches the real schema: a rename moves it
            // without touching a message row, so it is what the incremental
            // scan watches to know cached titles and workspaces are still good.
            "CREATE TABLE session (
                 id TEXT PRIMARY KEY,
                 directory TEXT NOT NULL,
                 title TEXT,
                 time_updated INTEGER NOT NULL
             );
             CREATE TABLE message (
                 id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 time_created INTEGER NOT NULL,
                 time_updated INTEGER NOT NULL,
                 data TEXT NOT NULL
             );
             INSERT INTO session (id, directory, title, time_updated)
             VALUES ('session-1', '/tmp/project', 'A session', 500);",
        )
        .unwrap();
        conn
    }

    fn timed_opencode_payload(id: &str, output: i64) -> String {
        format!(
            r#"{{
                "id": "{id}",
                "role": "assistant",
                "modelID": "claude-sonnet-4",
                "providerID": "anthropic",
                "tokens": {{ "input": 100, "output": {output}, "reasoning": 0, "cache": {{ "read": 0, "write": 0 }} }},
                "time": {{ "created": 1700000000000.0 }}
            }}"#
        )
    }

    fn insert_timed_opencode_row(conn: &rusqlite::Connection, id: &str, created: i64, output: i64) {
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, 'session-1', ?2, ?2, ?3)",
            rusqlite::params![id, created, timed_opencode_payload(id, output)],
        )
        .unwrap();
    }

    fn total_output_tokens(messages: &[UnifiedMessage]) -> i64 {
        messages.iter().map(|message| message.tokens.output).sum()
    }

    #[test]
    #[serial_test::serial]
    fn test_opencode_warm_scan_reads_only_changed_rows_and_agrees_with_a_cold_parse() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        let db_dir = source_home.path().join(".local/share/opencode");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("opencode.db");
        let conn = create_timed_opencode_db(&db_path);
        insert_timed_opencode_row(&conn, "msg-aaa", 1_000, 50);
        insert_timed_opencode_row(&conn, "msg-zzz", 2_000, 60);

        let cold = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["opencode".to_string()],
            None,
        );
        assert_eq!(cold.len(), 2);
        assert_eq!(total_output_tokens(&cold), 110);

        let entry = message_cache::SourceMessageCache::load()
            .get(
                message_cache::CacheIdentity::for_client(ClientId::OpenCode),
                &db_path,
            )
            .expect("the cold parse caches the database");
        assert!(
            entry.opencode_incremental.is_some(),
            "a cold parse has to leave the mark a warm scan resumes from"
        );

        // The oldest row, first by id, is rewritten long after it was
        // inserted -- the case an id-keyed mark would skip -- and a newer row
        // arrives alongside it.
        conn.execute(
            "UPDATE message SET data = ?2, time_updated = ?3 WHERE id = ?1",
            rusqlite::params!["msg-aaa", timed_opencode_payload("msg-aaa", 500), 9_000],
        )
        .unwrap();
        insert_timed_opencode_row(&conn, "msg-mmm", 9_500, 70);

        let rescans_before = sessions::opencode_schema::INCREMENTAL_RESCANS
            .load(std::sync::atomic::Ordering::Relaxed);
        let warm = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["opencode".to_string()],
            None,
        );
        assert_eq!(
            sessions::opencode_schema::INCREMENTAL_RESCANS
                .load(std::sync::atomic::Ordering::Relaxed),
            rescans_before + 1,
            "the warm scan must take the incremental path, not re-parse everything"
        );
        assert_eq!(warm.len(), 3);
        assert_eq!(
            total_output_tokens(&warm),
            630,
            "the rewritten row must be counted at its new value, once"
        );

        // Same database state, empty cache: the two paths have to agree.
        let fresh_cache_home = tempfile::TempDir::new().unwrap();
        let _fresh_cache_env = redirect_cache_home(fresh_cache_home.path());
        let recold = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["opencode".to_string()],
            None,
        );
        let mut warm_keys: Vec<Option<String>> = warm
            .iter()
            .map(|message| message.dedup_key.clone())
            .collect();
        let mut cold_keys: Vec<Option<String>> = recold
            .iter()
            .map(|message| message.dedup_key.clone())
            .collect();
        warm_keys.sort();
        cold_keys.sort();
        assert_eq!(warm_keys, cold_keys);
        assert_eq!(total_output_tokens(&warm), total_output_tokens(&recold));
    }

    #[test]
    #[serial_test::serial]
    fn test_opencode_warm_scan_removes_a_deleted_row_incrementally() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        let db_dir = source_home.path().join(".local/share/opencode");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("opencode.db");
        let conn = create_timed_opencode_db(&db_path);
        insert_timed_opencode_row(&conn, "msg-aaa", 1_000, 50);
        insert_timed_opencode_row(&conn, "msg-zzz", 2_000, 60);

        let cold = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["opencode".to_string()],
            None,
        );
        assert_eq!(cold.len(), 2);

        // OpenCode cascades a session delete onto its messages. The persisted
        // row provenance lets the warm scan remove exactly that cached source.
        conn.execute("DELETE FROM message WHERE id = 'msg-zzz'", [])
            .unwrap();

        let rescans_before = sessions::opencode_schema::INCREMENTAL_RESCANS
            .load(std::sync::atomic::Ordering::Relaxed);
        let warm = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["opencode".to_string()],
            None,
        );
        assert_eq!(
            sessions::opencode_schema::INCREMENTAL_RESCANS
                .load(std::sync::atomic::Ordering::Relaxed),
            rescans_before + 1,
            "an ordinary deletion should stay incremental"
        );
        assert_eq!(warm.len(), 1);
        assert_eq!(warm[0].dedup_key.as_deref(), Some("msg-aaa"));
        assert_eq!(total_output_tokens(&warm), 50);
    }

    #[test]
    #[serial_test::serial]
    fn ada_counts_calls_once_and_rescans_after_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let _env = redirect_cache_home(home.path());
        let db = home.path().join(".local/share/ada/ada.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            r#"PRAGMA journal_mode=WAL;
               PRAGMA wal_autocheckpoint=0;
               CREATE TABLE events (id TEXT PRIMARY KEY, session_id TEXT, ts_ns INTEGER,
                                    kind TEXT, tokens_in INTEGER, tokens_out INTEGER, payload BLOB);
               INSERT INTO events VALUES
               ('a','root',1756548001123456789,'assistant',100,12,CAST('{
                 "message_id":"m_1","model":"claude-opus-4-6","src":"anthropic-messages|anthropic/alias",
                 "content":[{"text":"private"}],"usage":{"cost_usd":0.015,
                 "cache_read_input_tokens":60,"cache_creation_input_tokens":10}}' AS BLOB)),
               ('b','child',1756548002000000000,'assistant',15,6,
                 '{"message_id":"m_2","src":"openai-completions|openrouter/vendor/model"}'),
               ('c','root',1756548003000000000,'compaction',30,3,
                 '{"message_id":"m_4","model":"summary","src":"openai-completions|openai/summary"}'),
               ('d','root',1756548004000000000,'agent_report',15,6,'{}'),
               ('e','root',1756548005000000000,'assistant',99,1,'{"message_id":"m_mock","model":"mock"}'),
               ('f','root',1756548006000000000,'assistant',10,9,'malformed'),
               ('g','root',1756548007000000000,'user',10,9,'{}'),
               ('h','root',1756548008000000000,'model_usage',40,1,
                 '{"message_id":"m_3","role":"reviewer","src":"system-one|cloudflare/clef-flash"}'),
               ('i','root',1756548008000000000,'model_usage',40,1,
                 '{"message_id":"m_5","role":"title","src":"openai-completions|openai/mini"}'),
               ('j','root',1756548009000000000,'compaction',30,3,'{"model":"missing-id"}');
               INSERT INTO events SELECT 'copy-'||id,'copy',ts_ns,kind,tokens_in,tokens_out,payload
                 FROM events WHERE id IN ('a','c','h','i');"#,
        )
        .unwrap();
        let scan = || {
            parse_all_messages_with_pricing(home.path().to_str().unwrap(), &["ada".into()], None)
        };
        let rows = scan();
        assert_eq!(rows.len(), 5);
        let reply = rows
            .iter()
            .find(|m| m.model_id == "claude-opus-4-6")
            .unwrap();
        assert_eq!(reply.timestamp, 1_756_548_001_123);
        assert_eq!(reply.provider_id, "anthropic");
        assert_eq!(reply.tokens.input, 30);
        assert_eq!(reply.tokens.cache_read, 60);
        assert_eq!(reply.tokens.cache_write, 10);
        assert_eq!(reply.tokens.total(), 112);
        assert_eq!(reply.cost, 0.015);
        let child = rows.iter().find(|m| m.session_id == "child").unwrap();
        assert_eq!(child.model_id, "vendor/model");
        assert_eq!(child.provider_id, "openrouter");
        let review = rows.iter().find(|m| m.model_id == "clef-flash").unwrap();
        assert_eq!(review.provider_id, "cloudflare");
        assert!(rows.iter().any(|m| m.model_id == "mini"));
        assert_eq!(rows.iter().map(|m| m.tokens.total()).sum::<i64>(), 248);

        conn.execute("DELETE FROM events WHERE session_id != 'copy'", [])
            .unwrap();
        assert_eq!(scan().len(), 4);
        conn.execute("DELETE FROM events", []).unwrap();
        assert!(scan().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn test_sqlite_source_cache_invalidates_on_wal_change() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let db_dir = source_home.path().join(".local/share/opencode");
            std::fs::create_dir_all(&db_dir).unwrap();
            let db_path = db_dir.join("opencode.db");

            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode=WAL;", [], |row| row.get(0))
                .unwrap();
            assert_eq!(journal_mode.to_lowercase(), "wal");
            conn.execute_batch(
                "PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE message (
                     id TEXT PRIMARY KEY,
                     session_id TEXT NOT NULL,
                     data TEXT NOT NULL
                 );",
            )
            .unwrap();

            let row_one = r#"{
                "role": "assistant",
                "modelID": "claude-sonnet-4",
                "providerID": "anthropic",
                "tokens": { "input": 100, "output": 50, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
                "time": { "created": 1700000000000.0 }
            }"#;
            let row_two = r#"{
                "role": "assistant",
                "modelID": "claude-sonnet-4",
                "providerID": "anthropic",
                "tokens": { "input": 120, "output": 60, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
                "time": { "created": 1700000001000.0 }
            }"#;

            conn.execute(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                rusqlite::params!["msg-1", "session-1", row_one],
            )
            .unwrap();

            let first_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );
            assert_eq!(first_messages.len(), 1);

            conn.execute(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                rusqlite::params!["msg-2", "session-1", row_two],
            )
            .unwrap();
            assert!(db_path.with_extension("db-wal").exists());

            let refreshed_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );
            assert_eq!(refreshed_messages.len(), 2);
        }
    }

    /// Seed `<home>/.openclaw/agents/<agent>/agent/openclaw-agent.sqlite` with
    /// one session whose transcript is `events`, returning the store path.
    fn seed_openclaw_agent_db(
        home: &std::path::Path,
        agent: &str,
        session_id: &str,
        harness: Option<&str>,
        events: &[String],
    ) -> std::path::PathBuf {
        use sessions::openclaw::test_fixtures::{
            create_agent_db, insert_event, insert_session_window,
        };
        let db_path = home
            .join(".openclaw/agents")
            .join(agent)
            .join("agent/openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            session_id,
            Some("anthropic"),
            Some("claude-opus-4-6"),
            harness,
        );
        for (seq, event) in events.iter().enumerate() {
            insert_event(
                &conn,
                session_id,
                seq as i64,
                event,
                1_756_548_000_000 + seq as i64 * 1000,
            );
        }
        drop(conn);
        db_path
    }

    fn openclaw_assistant_event(id: &str, input: i64, output: i64, timestamp_ms: i64) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":"u1","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}],"provider":"anthropic","model":"claude-opus-4-6","usage":{{"input":{input},"output":{output},"cacheRead":0,"cacheWrite":0,"totalTokens":{total},"cost":{{"total":0}}}},"stopReason":"stop","timestamp":{timestamp_ms}}}}}"#,
            total = input + output
        )
    }

    fn openclaw_dedup_keys(messages: &[UnifiedMessage]) -> Vec<String> {
        let mut keys: Vec<String> = messages
            .iter()
            .map(|message| {
                message
                    .dedup_key
                    .clone()
                    .expect("openclaw messages carry keys")
            })
            .collect();
        keys.sort();
        keys
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_counts_openclaw_sqlite_only_usage_across_agents() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        // No JSONL transcript anywhere: only the per-agent SQLite stores.
        let header = sessions::openclaw::test_fixtures::header_event("sess-main");
        seed_openclaw_agent_db(
            home,
            "main",
            "sess-main",
            Some("openclaw"),
            &[
                header,
                sessions::openclaw::test_fixtures::user_event("u1", "hi"),
                openclaw_assistant_event("a1", 100, 50, 1_756_548_001_000),
            ],
        );
        seed_openclaw_agent_db(
            home,
            "work",
            "sess-work",
            Some("codex"),
            &[
                sessions::openclaw::test_fixtures::header_event("sess-work"),
                openclaw_assistant_event("b1", 10, 5, 1_756_548_002_000),
            ],
        );

        let messages = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(messages.len(), 2);
        assert!(messages.iter().all(|message| message.client == "openclaw"));
        assert_eq!(
            openclaw_dedup_keys(&messages),
            vec![
                "openclaw:a1:1756548001000:100:50",
                "openclaw:b1:1756548002000:10:5"
            ]
        );
        let input_total: i64 = messages.iter().map(|message| message.tokens.input).sum();
        assert_eq!(input_total, 110);

        // A warm cache replays the same rows.
        let warm = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(openclaw_dedup_keys(&warm), openclaw_dedup_keys(&messages));
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_openclaw_sqlite_and_legacy_jsonl_do_not_double_count() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        // `openclaw doctor --fix` imported this session into SQLite and left
        // the JSONL original in `sessions/`: the same events in both stores.
        let migrated: Vec<String> = vec![
            sessions::openclaw::test_fixtures::header_event("sess-a"),
            r#"{"type":"model_change","id":"m1","provider":"anthropic","modelId":"claude-opus-4-6"}"#
                .to_string(),
            sessions::openclaw::test_fixtures::user_event("u1", "hi"),
            openclaw_assistant_event("a1", 100, 50, 1_756_548_001_000),
            openclaw_assistant_event("a2", 20, 10, 1_756_548_002_000),
        ];
        let sessions_dir = home.join(".openclaw/agents/main/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(sessions_dir.join("sess-a.jsonl"), migrated.join("\n")).unwrap();
        // A legacy session that was never migrated, and a reset archive
        // OpenClaw published from SQLite after the migration.
        std::fs::write(
            sessions_dir.join("sess-old.jsonl"),
            [
                sessions::openclaw::test_fixtures::header_event("sess-old"),
                openclaw_assistant_event("z1", 7, 3, 1_756_540_000_000),
            ]
            .join("\n"),
        )
        .unwrap();
        std::fs::write(
            sessions_dir.join("sess-reset.jsonl.reset.2026-08-30T10-00-00.000Z"),
            [
                sessions::openclaw::test_fixtures::header_event("sess-reset"),
                openclaw_assistant_event("r1", 5, 5, 1_756_541_000_000),
            ]
            .join("\n"),
        )
        .unwrap();

        seed_openclaw_agent_db(home, "main", "sess-a", None, &migrated);
        // A session that only ever existed in SQLite.
        seed_openclaw_agent_db(
            home,
            "work",
            "sess-new",
            None,
            &[
                sessions::openclaw::test_fixtures::header_event("sess-new"),
                openclaw_assistant_event("n1", 1, 1, 1_756_548_003_000),
            ],
        );

        let expected_keys = vec![
            "openclaw:a1:1756548001000:100:50",
            "openclaw:a2:1756548002000:20:10",
            "openclaw:n1:1756548003000:1:1",
            "openclaw:r1:1756541000000:5:5",
            "openclaw:z1:1756540000000:7:3",
        ];

        let cold = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(openclaw_dedup_keys(&cold), expected_keys);
        let input_total: i64 = cold.iter().map(|message| message.tokens.input).sum();
        assert_eq!(input_total, 100 + 20 + 1 + 7 + 5);

        // Cached entries keep their keys, so a warm scan collapses the same way.
        let warm = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(openclaw_dedup_keys(&warm), expected_keys);
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_sqlite_source_cache_invalidates_on_wal_only_commit() {
        use sessions::openclaw::test_fixtures::{
            create_agent_db, header_event, insert_event, insert_session_window,
        };
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let db_path = home.join(".openclaw/agents/main/agent/openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        // Keep every commit in the WAL, the way a running gateway between
        // checkpoints does, so the main file never changes.
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        insert_event(
            &conn,
            "sess-a",
            0,
            &header_event("sess-a"),
            1_756_548_000_000,
        );
        insert_event(
            &conn,
            "sess-a",
            1,
            &openclaw_assistant_event("a1", 100, 50, 1_756_548_001_000),
            1_756_548_001_000,
        );

        let first = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(
            openclaw_dedup_keys(&first),
            vec!["openclaw:a1:1756548001000:100:50"]
        );
        let main_len_before = std::fs::metadata(&db_path).unwrap().len();

        insert_event(
            &conn,
            "sess-a",
            2,
            &openclaw_assistant_event("a2", 20, 10, 1_756_548_002_000),
            1_756_548_002_000,
        );
        let wal_path = db_path.with_file_name("openclaw-agent.sqlite-wal");
        assert!(wal_path.exists(), "the commit must have gone to the WAL");
        assert_eq!(
            std::fs::metadata(&db_path).unwrap().len(),
            main_len_before,
            "the main database file must be untouched, so only the WAL can reveal the row"
        );

        let refreshed = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(
            openclaw_dedup_keys(&refreshed),
            vec![
                "openclaw:a1:1756548001000:100:50",
                "openclaw:a2:1756548002000:20:10"
            ]
        );
        drop(conn);
    }

    /// The assistant row OpenClaw mirrors from a Codex app-server turn: only
    /// the last model response's usage (400/800/300 input/cached/output),
    /// keyed by the Codex thread and turn.
    fn openclaw_codex_mirror_event(
        id: &str,
        thread: &str,
        turn: &str,
        timestamp_ms: i64,
    ) -> String {
        openclaw_codex_mirror_event_with_usage(id, thread, turn, timestamp_ms, (400, 800, 300))
    }

    /// [`openclaw_codex_mirror_event`] with the mirrored usage spelled out as
    /// `(input, cacheRead, output)`.
    fn openclaw_codex_mirror_event_with_usage(
        id: &str,
        thread: &str,
        turn: &str,
        timestamp_ms: i64,
        (input, cache_read, output): (i64, i64, i64),
    ) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":"u1","message":{{"role":"assistant","content":[{{"type":"text","text":"done"}}],"api":"openai-chatgpt-responses","provider":"openai","model":"gpt-5.2-codex","usage":{{"input":{input},"output":{output},"cacheRead":{cache_read},"cacheWrite":0,"totalTokens":{total},"cost":{{"total":0}}}},"idempotencyKey":"codex-app-server:{thread}:{turn}:assistant","__openclaw":{{"mirrorOrigin":"codex-app-server","mirrorIdentity":"{turn}:assistant"}},"stopReason":"stop","timestamp":{timestamp_ms}}}}}"#,
            total = input + cache_read + output
        )
    }

    /// One model response of a Codex turn as `last_token_usage` reports it:
    /// `(input_tokens, cached_input_tokens, output_tokens)`, input inclusive
    /// of cached.
    type CodexResponse = (i64, i64, i64);

    /// A Codex rollout of the given turns, each announced by `task_started`
    /// and `turn_context` carrying its `turn_id` the way current Codex writes
    /// them, then one token_count per response with cumulative totals.
    fn openclaw_codex_rollout_with_turns(
        thread: &str,
        originator: &str,
        turns: &[(&str, &[CodexResponse])],
    ) -> String {
        openclaw_codex_rollout_lines(thread, originator, turns, 1).join("\n") + "\n"
    }

    /// The lines [`openclaw_codex_rollout_with_turns`] appends for `turns`
    /// alone, timestamped from minute `minute`, so a test can extend a
    /// rollout the way Codex does when a later turn runs.
    fn openclaw_codex_rollout_turn_lines(
        turns: &[(&str, &[CodexResponse])],
        minute: usize,
        totals: &mut CodexResponse,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        for (turn_index, (turn_id, responses)) in turns.iter().enumerate() {
            let minute = minute + turn_index;
            lines.push(format!(
                r#"{{"timestamp":"2026-08-30T10:{minute:02}:00Z","type":"event_msg","payload":{{"type":"task_started","turn_id":"{turn_id}","started_at":{}}}}}"#,
                1_756_548_000 + minute as i64 * 60
            ));
            lines.push(format!(
                r#"{{"timestamp":"2026-08-30T10:{minute:02}:00Z","type":"turn_context","payload":{{"turn_id":"{turn_id}","model":"gpt-5.2-codex"}}}}"#
            ));
            for (second, (input, cached, output)) in responses.iter().enumerate() {
                totals.0 += input;
                totals.1 += cached;
                totals.2 += output;
                lines.push(format!(
                    r#"{{"timestamp":"2026-08-30T10:{minute:02}:{:02}Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{},"cached_input_tokens":{},"output_tokens":{}}},"last_token_usage":{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output}}}}}}}}}"#,
                    second + 1,
                    totals.0,
                    totals.1,
                    totals.2
                ));
            }
        }
        lines
    }

    fn openclaw_codex_rollout_lines(
        thread: &str,
        originator: &str,
        turns: &[(&str, &[CodexResponse])],
        minute: usize,
    ) -> Vec<String> {
        let mut lines = vec![format!(
            r#"{{"timestamp":"2026-08-30T10:00:00Z","type":"session_meta","payload":{{"id":"{thread}","originator":"{originator}","source":"cli","model_provider":"openai","cwd":"/home/alice/.openclaw/workspace"}}}}"#
        )];
        let mut totals = (0, 0, 0);
        lines.extend(openclaw_codex_rollout_turn_lines(
            turns,
            minute,
            &mut totals,
        ));
        lines
    }

    /// The two responses of [`openclaw_codex_rollout`] as a turn: 1000/700/50
    /// and 1200/800/300 input/cached/output, which the codex parser reports
    /// as 300/700/50 and 400/800/300 input/cache_read/output.
    const OPENCLAW_CODEX_TURN_1: &[CodexResponse] = &[(1000, 700, 50), (1200, 800, 300)];

    /// A Codex rollout of one OpenClaw-driven turn with two model responses
    /// (a tool call, then the final answer): 1000/700/50 and 1200/800/300
    /// input/cached/output.
    fn openclaw_codex_rollout(thread: &str, originator: &str) -> String {
        format!(
            concat!(
                r#"{{"timestamp":"2026-08-30T10:00:00Z","type":"session_meta","payload":{{"id":"{thread}","originator":"{originator}","source":"cli","model_provider":"openai","cwd":"/home/alice/.openclaw/workspace"}}}}"#,
                "\n",
                r#"{{"timestamp":"2026-08-30T10:00:01Z","type":"turn_context","payload":{{"model":"gpt-5.2-codex"}}}}"#,
                "\n",
                r#"{{"timestamp":"2026-08-30T10:00:02Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":1000,"cached_input_tokens":700,"output_tokens":50}},"last_token_usage":{{"input_tokens":1000,"cached_input_tokens":700,"output_tokens":50}}}}}}}}"#,
                "\n",
                r#"{{"timestamp":"2026-08-30T10:00:05Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":2200,"cached_input_tokens":1500,"output_tokens":350}},"last_token_usage":{{"input_tokens":1200,"cached_input_tokens":800,"output_tokens":300}}}}}}}}"#,
                "\n"
            ),
            thread = thread,
            originator = originator,
        )
    }

    const OPENCLAW_CODEX_THREAD: &str = "0192f3a4-5b6c-7d8e-9f01-23456789abcd";

    fn openclaw_usage_by_client_session(
        messages: &[UnifiedMessage],
    ) -> Vec<(String, String, i64, i64, i64)> {
        let mut rows: Vec<(String, String, i64, i64, i64)> = messages
            .iter()
            .map(|message| {
                (
                    message.client.clone(),
                    message.session_id.clone(),
                    message.tokens.input,
                    message.tokens.cache_read,
                    message.tokens.output,
                )
            })
            .collect();
        rows.sort();
        rows
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_codex_home_rollout_replaces_the_transcript_mirror_rows() {
        // Default OpenClaw: Codex app-server runs with CODEX_HOME inside the
        // agent dir, so the rollout sits under `agent/codex-home/sessions`.
        // The transcript mirrors only the final response (400/800/300); the
        // rollout has both responses. The rollout wins, under the OpenClaw
        // session, and the mirror row goes; OpenClaw's own runtime turns in
        // the same session are untouched.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let rollout_dir = home.join(".openclaw/agents/main/agent/codex-home/sessions/2026/08/30");
        std::fs::create_dir_all(&rollout_dir).unwrap();
        std::fs::write(
            rollout_dir.join(format!(
                "rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}.jsonl"
            )),
            openclaw_codex_rollout(OPENCLAW_CODEX_THREAD, "openclaw"),
        )
        .unwrap();
        // Other files Codex keeps in its home are not usage in any format.
        std::fs::write(
            home.join(".openclaw/agents/main/agent/codex-home/history.jsonl"),
            "{\"session_id\":\"x\",\"ts\":1,\"text\":\"ls\"}\n",
        )
        .unwrap();

        seed_openclaw_agent_db(
            home,
            "main",
            "sess-codex",
            Some("codex"),
            &[
                sessions::openclaw::test_fixtures::header_event("sess-codex"),
                sessions::openclaw::test_fixtures::user_event("u1", "hi"),
                openclaw_codex_mirror_event(
                    "m1",
                    OPENCLAW_CODEX_THREAD,
                    "turn-1",
                    1_756_548_005_000,
                ),
                // A turn this session ran on OpenClaw's own runtime afterwards.
                openclaw_assistant_event("a2", 30, 10, 1_756_548_009_000),
            ],
        );

        let expected = vec![
            ("openclaw".to_string(), "sess-codex".to_string(), 30, 0, 10),
            (
                "openclaw".to_string(),
                "sess-codex".to_string(),
                300,
                700,
                50,
            ),
            (
                "openclaw".to_string(),
                "sess-codex".to_string(),
                400,
                800,
                300,
            ),
        ];

        let cold = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string(), "codex".to_string()],
            None,
        );
        assert_eq!(openclaw_usage_by_client_session(&cold), expected);
        assert!(cold.iter().all(|message| message.client == "openclaw"));

        let warm = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string(), "codex".to_string()],
            None,
        );
        assert_eq!(openclaw_usage_by_client_session(&warm), expected);
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_codex_mirror_rows_stay_when_no_rollout_was_read() {
        // No rollout anywhere for this thread (ephemeral, pruned, or on a
        // paired node): the mirror's last-response usage is the only record
        // and must remain.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        seed_openclaw_agent_db(
            home,
            "main",
            "sess-codex",
            Some("codex"),
            &[
                sessions::openclaw::test_fixtures::header_event("sess-codex"),
                openclaw_codex_mirror_event(
                    "m1",
                    OPENCLAW_CODEX_THREAD,
                    "turn-1",
                    1_756_548_005_000,
                ),
            ],
        );

        let messages = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string(), "codex".to_string()],
            None,
        );
        assert_eq!(
            openclaw_usage_by_client_session(&messages),
            vec![(
                "openclaw".to_string(),
                "sess-codex".to_string(),
                400,
                800,
                300
            )]
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_originated_rollouts_in_the_user_codex_home_are_openclaw_usage() {
        // `appServer.homeScope: "user"` (or a supervision branch) makes
        // OpenClaw create its Codex threads in the user's own `~/.codex`,
        // where the codex scanner reads them. Their originator names
        // OpenClaw, so the codex lane hands them to the openclaw lane, which
        // replaces the transcript's mirror row with them. The user's own
        // Codex threads keep counting under codex.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let codex_dir = home.join(".codex/sessions/2026/08/30");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join(format!(
                "rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}.jsonl"
            )),
            openclaw_codex_rollout(OPENCLAW_CODEX_THREAD, "openclaw"),
        )
        .unwrap();
        std::fs::write(
            codex_dir
                .join("rollout-2026-08-30T11-00-00-11111111-2222-3333-4444-555555555555.jsonl"),
            openclaw_codex_rollout("11111111-2222-3333-4444-555555555555", "codex-tui"),
        )
        .unwrap();

        seed_openclaw_agent_db(
            home,
            "main",
            "sess-codex",
            Some("codex"),
            &[
                sessions::openclaw::test_fixtures::header_event("sess-codex"),
                openclaw_codex_mirror_event(
                    "m1",
                    OPENCLAW_CODEX_THREAD,
                    "turn-1",
                    1_756_548_005_000,
                ),
            ],
        );

        let both = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["codex".to_string(), "openclaw".to_string()],
            None,
        );
        assert_eq!(
            openclaw_usage_by_client_session(&both),
            vec![
                (
                    "codex".to_string(),
                    "rollout-2026-08-30T11-00-00-11111111-2222-3333-4444-555555555555".to_string(),
                    300,
                    700,
                    50
                ),
                (
                    "codex".to_string(),
                    "rollout-2026-08-30T11-00-00-11111111-2222-3333-4444-555555555555".to_string(),
                    400,
                    800,
                    300
                ),
                (
                    "openclaw".to_string(),
                    "sess-codex".to_string(),
                    300,
                    700,
                    50
                ),
                (
                    "openclaw".to_string(),
                    "sess-codex".to_string(),
                    400,
                    800,
                    300
                ),
            ]
        );

        // A warm scan replays the same partition from the cache.
        let warm = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["codex".to_string(), "openclaw".to_string()],
            None,
        );
        assert_eq!(
            openclaw_usage_by_client_session(&warm),
            openclaw_usage_by_client_session(&both)
        );

        // Asking for codex alone never shows OpenClaw's turns under codex.
        let codex_only =
            parse_all_messages_with_pricing(home.to_str().unwrap(), &["codex".to_string()], None);
        assert_eq!(codex_only.len(), 2);
        assert!(codex_only.iter().all(|message| message.client == "codex"));

        // Asking for openclaw alone still finds the rollout in the user's
        // Codex home (the scanner walks it as a lookup) and never shows the
        // user's own Codex thread.
        let openclaw_only = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(
            openclaw_usage_by_client_session(&openclaw_only),
            vec![
                (
                    "openclaw".to_string(),
                    "sess-codex".to_string(),
                    300,
                    700,
                    50
                ),
                (
                    "openclaw".to_string(),
                    "sess-codex".to_string(),
                    400,
                    800,
                    300
                ),
            ]
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_mirror_rows_yield_to_a_thread_the_codex_lane_counted() {
        // Supervision lets OpenClaw resume a thread the user created in their
        // own Codex home. The rollout keeps its original originator, so the
        // codex lane counts it; OpenClaw's mirror of the turns it drove must
        // then go, or the turns count under both clients.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let codex_dir = home.join(".codex/sessions/2026/08/30");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join(format!(
                "rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}.jsonl"
            )),
            openclaw_codex_rollout(OPENCLAW_CODEX_THREAD, "Codex Desktop"),
        )
        .unwrap();

        seed_openclaw_agent_db(
            home,
            "main",
            "sess-codex",
            Some("codex"),
            &[
                sessions::openclaw::test_fixtures::header_event("sess-codex"),
                openclaw_codex_mirror_event(
                    "m1",
                    OPENCLAW_CODEX_THREAD,
                    "turn-1",
                    1_756_548_005_000,
                ),
                openclaw_assistant_event("a2", 30, 10, 1_756_548_009_000),
            ],
        );

        let expected = vec![
            (
                "codex".to_string(),
                format!("rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}"),
                300,
                700,
                50,
            ),
            (
                "codex".to_string(),
                format!("rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}"),
                400,
                800,
                300,
            ),
            ("openclaw".to_string(), "sess-codex".to_string(), 30, 0, 10),
        ];
        let cold = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["codex".to_string(), "openclaw".to_string()],
            None,
        );
        assert_eq!(openclaw_usage_by_client_session(&cold), expected);
        let warm = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["codex".to_string(), "openclaw".to_string()],
            None,
        );
        assert_eq!(openclaw_usage_by_client_session(&warm), expected);

        // With codex not requested, nothing is counted under codex, so the
        // mirror is the only record of those turns and stays.
        let openclaw_only = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(
            openclaw_usage_by_client_session(&openclaw_only),
            vec![
                ("openclaw".to_string(), "sess-codex".to_string(), 30, 0, 10),
                (
                    "openclaw".to_string(),
                    "sess-codex".to_string(),
                    400,
                    800,
                    300
                ),
            ]
        );
    }

    /// missuo/tokens#109: Codex compresses older rollouts in place to
    /// `.jsonl.zst`. A compressed-only session counts, and a session present
    /// as both `.jsonl` and `.jsonl.zst` (or copied into `archived_sessions`
    /// compressed) counts once, through the cold cached scan, the warm scan,
    /// and the direct aggregate. One rollout carries a `session_meta` id and
    /// one relies on the name-derived id, so both dedup scopes are covered.
    #[test]
    #[serial_test::serial]
    fn test_codex_compressed_rollouts_count_once_across_aggregate_paths() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = client_scan_root(source_home.path(), ClientId::Codex).join("2026/10/01");
        let archived_dir = source_home.path().join(".codex/archived_sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&archived_dir).unwrap();

        let rollout = |meta: Option<&str>, day: u32, input: i64| {
            let mut lines = Vec::new();
            if let Some(id) = meta {
                lines.push(format!(
                    r#"{{"timestamp":"2026-10-{day:02}T00:00:00Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/tmp/project","originator":"codex_cli_rs"}}}}"#
                ));
            }
            lines.push(format!(
                r#"{{"timestamp":"2026-10-{day:02}T00:00:00Z","type":"turn_context","payload":{{"model":"gpt-5"}}}}"#
            ));
            lines.push(format!(
                r#"{{"timestamp":"2026-10-{day:02}T00:00:01Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{input},"cached_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":{}}},"last_token_usage":{{"input_tokens":{input},"cached_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":{}}}}}}}}}"#,
                input + 10,
                input + 10
            ));
            lines.join("\n") + "\n"
        };
        let compress = |text: &str| zstd::encode_all(text.as_bytes(), 3).unwrap();

        // Session A: plain and compressed side by side (Codex mid-compression,
        // or a manual decompress), with a session_meta id.
        let a_name = "rollout-2026-10-01T00-00-00-0199a000-0000-7000-8000-00000000000a.jsonl";
        let a = rollout(Some("0199a000-0000-7000-8000-00000000000a"), 1, 100);
        std::fs::write(sessions_dir.join(a_name), &a).unwrap();
        std::fs::write(sessions_dir.join(format!("{a_name}.zst")), compress(&a)).unwrap();
        // Session B: plain in sessions, a compressed copy in
        // archived_sessions; no session_meta, so its dedup scope is the
        // name-derived session id, which must ignore the `.zst`.
        let b_name = "rollout-2026-10-02T00-00-00-0199a000-0000-7000-8000-00000000000b.jsonl";
        let b = rollout(None, 2, 1000);
        std::fs::write(sessions_dir.join(b_name), &b).unwrap();
        std::fs::write(archived_dir.join(format!("{b_name}.zst")), compress(&b)).unwrap();
        // Session C: compressed only.
        let c_name = "rollout-2026-10-03T00-00-00-0199a000-0000-7000-8000-00000000000c.jsonl.zst";
        let c = rollout(Some("0199a000-0000-7000-8000-00000000000c"), 3, 10000);
        std::fs::write(sessions_dir.join(c_name), compress(&c)).unwrap();

        let clients = vec!["codex".to_string()];
        let home = source_home.path().to_str().unwrap();
        let cold = parse_all_messages_with_pricing(home, &clients, None);
        let warm = parse_all_messages_with_pricing(home, &clients, None);

        for (label, messages) in [("cold", &cold), ("warm", &warm)] {
            assert_eq!(messages.len(), 3, "{label}");
            assert_eq!(
                messages.iter().map(|m| m.tokens.input).sum::<i64>(),
                11100,
                "{label}"
            );
        }
        assert_eq!(warm, cold);

        // The compressed archives were cached as complete, so the warm scan
        // served them without a reparse.
        let persisted = message_cache::SourceMessageCache::load();
        for path in [
            sessions_dir.join(format!("{a_name}.zst")),
            archived_dir.join(format!("{b_name}.zst")),
            sessions_dir.join(c_name),
        ] {
            assert!(
                persisted
                    .get(
                        message_cache::CacheIdentity::for_client(ClientId::Codex),
                        &path
                    )
                    .is_some_and(|entry| entry.messages.len() == 1),
                "{} should be cached",
                path.display()
            );
        }
    }

    /// Carried over from #1291, which #1285 made necessary and this branch
    /// makes redundant: a plain transcript and its zstd archive in one
    /// sessions directory count each event once through the cached cold
    /// scan, the warm scan, and the direct aggregate, while archive-only
    /// history survives and events with no id stay distinct rather than
    /// collapsing on usage alone.
    #[test]
    #[serial_test::serial]
    fn test_openclaw_plain_and_compressed_archives_dedup_events_across_aggregate_paths() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = client_scan_root(source_home.path(), ClientId::OpenClaw)
            .join("main")
            .join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let model_change =
            r#"{"type":"model_change","provider":"anthropic","modelId":"claude-sonnet-4-6"}"#;
        let shared = r#"{"type":"message","id":"shared-event","message":{"role":"assistant","content":[{"type":"text","text":"shared"}],"usage":{"input":100,"output":10},"timestamp":1788566869000}}"#;
        let distinct = r#"{"type":"message","id":"distinct-event","message":{"role":"assistant","content":[{"type":"text","text":"distinct"}],"usage":{"input":100,"output":10},"timestamp":1788566869000}}"#;
        let plain_idless = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"plain idless"}],"usage":{"input":7,"output":1},"timestamp":1788566870000}}"#;
        let archive_only = r#"{"type":"message","id":"archive-only","message":{"role":"assistant","content":[{"type":"text","text":"older history"}],"usage":{"input":40,"output":4},"timestamp":1788566800000}}"#;
        let archive_idless = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"archive idless"}],"usage":{"input":7,"output":1},"timestamp":1788566870000}}"#;

        std::fs::write(
            sessions_dir.join("session.jsonl"),
            [model_change, shared, distinct, plain_idless].join("\n"),
        )
        .unwrap();
        let archive = [model_change, archive_only, shared, archive_idless].join("\n");
        std::fs::write(
            sessions_dir.join("session.jsonl.deleted.2026-09-05T00-00-00.000Z.zst"),
            zstd::encode_all(archive.as_bytes(), 0).unwrap(),
        )
        .unwrap();

        let clients = vec!["openclaw".to_string()];
        let home = source_home.path().to_str().unwrap();
        let cold = parse_all_messages_with_pricing(home, &clients, None);
        let warm = parse_all_messages_with_pricing(home, &clients, None);

        for (path, messages) in [("cold", &cold), ("warm", &warm)] {
            assert_eq!(messages.len(), 5, "{path}");
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                254,
                "{path}",
            );
        }
        assert_eq!(warm, cold);
        assert_eq!(
            cold.iter()
                .filter(|message| {
                    message.dedup_key.as_deref()
                        == Some("openclaw:shared-event:1788566869000:100:10")
                })
                .count(),
            1,
        );
        assert_eq!(
            cold.iter()
                .filter(|message| message.dedup_key.is_none())
                .count(),
            2,
            "events without ids must stay distinct rather than collapsing on usage",
        );
    }
    #[test]
    #[serial_test::serial]
    fn test_openclaw_fork_copies_count_once_across_stores_and_sessions() {
        // `/fork` copies the visible transcript into a new session with the
        // same event ids, timestamps and usage, and the legacy JSONL of the
        // original may still be on disk beside the SQLite rows. One spend,
        // three copies, one count.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let original = openclaw_assistant_event("a1", 100, 50, 1_756_548_001_000);
        let sessions_dir = home.join(".openclaw/agents/main/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("sess-a.jsonl"),
            [
                sessions::openclaw::test_fixtures::header_event("sess-a"),
                original.clone(),
            ]
            .join("\n"),
        )
        .unwrap();
        {
            use sessions::openclaw::test_fixtures::{
                create_agent_db, header_event, insert_event, insert_session_window,
            };
            let db_path = home.join(".openclaw/agents/main/agent/openclaw-agent.sqlite");
            let conn = create_agent_db(&db_path);
            for session in ["sess-a", "sess-fork"] {
                insert_session_window(
                    &conn,
                    session,
                    Some("anthropic"),
                    Some("claude-opus-4-6"),
                    None,
                );
                insert_event(&conn, session, 0, &header_event(session), 1);
                insert_event(&conn, session, 1, &original, 1_756_548_001_000);
            }
            // The fork's own new turn.
            insert_event(
                &conn,
                "sess-fork",
                2,
                &openclaw_assistant_event("f1", 7, 3, 1_756_548_500_000),
                1_756_548_500_000,
            );
        }

        let messages = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(
            openclaw_dedup_keys(&messages),
            vec![
                "openclaw:a1:1756548001000:100:50",
                "openclaw:f1:1756548500000:7:3"
            ]
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_rollout_stands_in_only_for_the_turns_it_holds() {
        // The rollout holds turn 1 (two responses) and nothing of turn 2: it
        // was cut short, or turn 2 ran after it was read. Its record replaces
        // the transcript's mirror row for turn 1; the mirror row for turn 2 is
        // the only record of that turn and stays. Once turn 2 is appended to
        // the rollout, its mirror row yields too. Both lanes, and the cached
        // lane through a warm scan and an incremental resume.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let rollout_dir = home.join(".openclaw/agents/main/agent/codex-home/sessions/2026/08/30");
        std::fs::create_dir_all(&rollout_dir).unwrap();
        let rollout_path = rollout_dir.join(format!(
            "rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}.jsonl"
        ));
        std::fs::write(
            &rollout_path,
            openclaw_codex_rollout_with_turns(
                OPENCLAW_CODEX_THREAD,
                "openclaw",
                &[("turn-1", OPENCLAW_CODEX_TURN_1)],
            ),
        )
        .unwrap();
        seed_openclaw_agent_db(
            home,
            "main",
            "sess-codex",
            Some("codex"),
            &[
                sessions::openclaw::test_fixtures::header_event("sess-codex"),
                openclaw_codex_mirror_event(
                    "m1",
                    OPENCLAW_CODEX_THREAD,
                    "turn-1",
                    1_756_548_005_000,
                ),
                openclaw_codex_mirror_event_with_usage(
                    "m2",
                    OPENCLAW_CODEX_THREAD,
                    "turn-2",
                    1_756_548_065_000,
                    (60, 20, 12),
                ),
            ],
        );
        let clients = ["openclaw".to_string(), "codex".to_string()];
        let row = |input, cache_read, output| {
            (
                "openclaw".to_string(),
                "sess-codex".to_string(),
                input,
                cache_read,
                output,
            )
        };

        let expected = vec![row(60, 20, 12), row(300, 700, 50), row(400, 800, 300)];
        let cold = parse_all_messages_with_pricing(home.to_str().unwrap(), &clients, None);
        assert_eq!(openclaw_usage_by_client_session(&cold), expected);
        let warm = parse_all_messages_with_pricing(home.to_str().unwrap(), &clients, None);
        assert_eq!(openclaw_usage_by_client_session(&warm), expected);

        // Turn 2 reaches the rollout: one response of 500/100/40.
        let mut totals = (2200, 1500, 350);
        let appended =
            openclaw_codex_rollout_turn_lines(&[("turn-2", &[(500, 100, 40)])], 1, &mut totals)
                .join("\n")
                + "\n";
        {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .append(true)
                .open(&rollout_path)
                .unwrap()
                .write_all(appended.as_bytes())
                .unwrap();
        }
        let expected = vec![row(300, 700, 50), row(400, 100, 40), row(400, 800, 300)];
        let resumed = parse_all_messages_with_pricing(home.to_str().unwrap(), &clients, None);
        assert_eq!(openclaw_usage_by_client_session(&resumed), expected);
        let warm = parse_all_messages_with_pricing(home.to_str().unwrap(), &clients, None);
        assert_eq!(openclaw_usage_by_client_session(&warm), expected);
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_rollout_without_turn_ids_stands_in_for_its_whole_thread() {
        // A rollout written before Codex stamped `turn_id` on its turns
        // cannot be matched per turn. It stands in for the whole thread,
        // which is what the lanes did before coverage was per turn and all
        // such a rollout allows.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let rollout_dir = home.join(".openclaw/agents/main/agent/codex-home/sessions/2026/08/30");
        std::fs::create_dir_all(&rollout_dir).unwrap();
        std::fs::write(
            rollout_dir.join(format!(
                "rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}.jsonl"
            )),
            openclaw_codex_rollout(OPENCLAW_CODEX_THREAD, "openclaw"),
        )
        .unwrap();
        seed_openclaw_agent_db(
            home,
            "main",
            "sess-codex",
            Some("codex"),
            &[
                sessions::openclaw::test_fixtures::header_event("sess-codex"),
                openclaw_codex_mirror_event(
                    "m1",
                    OPENCLAW_CODEX_THREAD,
                    "turn-1",
                    1_756_548_005_000,
                ),
                openclaw_codex_mirror_event_with_usage(
                    "m2",
                    OPENCLAW_CODEX_THREAD,
                    "turn-2",
                    1_756_548_065_000,
                    (60, 20, 12),
                ),
            ],
        );
        let clients = ["openclaw".to_string()];
        let expected = vec![
            (
                "openclaw".to_string(),
                "sess-codex".to_string(),
                300,
                700,
                50,
            ),
            (
                "openclaw".to_string(),
                "sess-codex".to_string(),
                400,
                800,
                300,
            ),
        ];
        let cold = parse_all_messages_with_pricing(home.to_str().unwrap(), &clients, None);
        assert_eq!(openclaw_usage_by_client_session(&cold), expected);
        let warm = parse_all_messages_with_pricing(home.to_str().unwrap(), &clients, None);
        assert_eq!(openclaw_usage_by_client_session(&warm), expected);
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_codex_home_rollout_counts_once_when_codex_home_points_at_it() {
        // `CODEX_HOME` aimed at an agent's codex-home makes the Codex roots
        // overlap the OpenClaw agents tree. The rollout's originator does not
        // name OpenClaw (an older OpenClaw), so by metadata alone the codex
        // lane would count it under codex while the openclaw lane counts it
        // by location, each behind its own dedup set. The scanner decides
        // ownership once: the openclaw lane alone reads it.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let codex_home = home.join(".openclaw/agents/main/agent/codex-home");
        let rollout_dir = codex_home.join("sessions/2026/08/30");
        std::fs::create_dir_all(&rollout_dir).unwrap();
        std::fs::write(
            rollout_dir.join(format!(
                "rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}.jsonl"
            )),
            openclaw_codex_rollout_with_turns(
                OPENCLAW_CODEX_THREAD,
                "codex-tui",
                &[("turn-1", OPENCLAW_CODEX_TURN_1)],
            ),
        )
        .unwrap();
        seed_openclaw_agent_db(
            home,
            "main",
            "sess-codex",
            Some("codex"),
            &[
                sessions::openclaw::test_fixtures::header_event("sess-codex"),
                openclaw_codex_mirror_event(
                    "m1",
                    OPENCLAW_CODEX_THREAD,
                    "turn-1",
                    1_756_548_005_000,
                ),
            ],
        );
        let mut env = crate::paths::test_env::EnvGuard::capture(&[
            "CODEX_HOME",
            "TOKENS_EXTRA_DIRS",
            "TOKENS_HEADLESS_DIR",
        ]);
        env.set("CODEX_HOME", &codex_home);
        env.remove("TOKENS_EXTRA_DIRS");
        env.remove("TOKENS_HEADLESS_DIR");

        let both = ["codex".to_string(), "openclaw".to_string()];
        let expected = vec![
            (
                "openclaw".to_string(),
                "sess-codex".to_string(),
                300,
                700,
                50,
            ),
            (
                "openclaw".to_string(),
                "sess-codex".to_string(),
                400,
                800,
                300,
            ),
        ];
        for _ in 0..2 {
            let messages = parse_all_messages_with_pricing_with_cache_policy(
                home.to_str().unwrap(),
                &both,
                None,
                true,
                &scanner::ScannerSettings::default(),
                SourceCachePolicy::Persistent,
            );
            assert_eq!(openclaw_usage_by_client_session(&messages), expected);
        }

        // Without openclaw in the request the agents tree is never walked,
        // and the rollout is what its metadata says: Codex usage in the
        // directory the user pointed Codex at.
        let codex_only = parse_all_messages_with_pricing_with_cache_policy(
            home.to_str().unwrap(),
            &["codex".to_string()],
            None,
            true,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::Persistent,
        );
        assert_eq!(codex_only.len(), 2);
        assert!(codex_only.iter().all(|message| message.client == "codex"));
    }

    const EXEC_THREAD: &str = "01a0b007-2e53-70a0-8b1f-04212dd8dd11";

    fn write_exec_capture(dir: &std::path::Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(name),
            format!(
                "{}\n{}\n{}\n",
                format_args!(r#"{{"type":"thread.started","thread_id":"{EXEC_THREAD}"}}"#),
                r#"{"type":"turn.started"}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":20826,"cached_input_tokens":12928,"cache_write_input_tokens":0,"output_tokens":5,"reasoning_output_tokens":0}}"#,
            ),
        )
        .unwrap();
    }

    fn write_exec_rollout(codex_home: &std::path::Path) {
        let dir = codex_home.join("sessions/2026/09/17");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("rollout-2026-09-17T08-40-55-{EXEC_THREAD}.jsonl")),
            format!(
                "{}\n{}\n{}\n",
                format_args!(r#"{{"timestamp":"2026-09-17T15:40:55.800Z","type":"session_meta","payload":{{"id":"{EXEC_THREAD}","source":"exec","originator":"codex_exec","cwd":"/tmp/exec"}}}}"#),
                r#"{"timestamp":"2026-09-17T15:40:56.000Z","type":"turn_context","payload":{"model":"gpt-6-astra","cwd":"/tmp/exec"}}"#,
                r#"{"timestamp":"2026-09-17T15:41:02.807Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20826,"cached_input_tokens":12928,"output_tokens":5,"reasoning_output_tokens":0},"last_token_usage":{"input_tokens":20826,"cached_input_tokens":12928,"output_tokens":5,"reasoning_output_tokens":0}}}}"#,
            ),
        )
        .unwrap();
    }

    fn codex_totals(home: &std::path::Path) -> i64 {
        parse_all_messages_with_pricing_with_cache_policy(
            home.to_str().unwrap(),
            &["codex".to_string()],
            None,
            true,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::Persistent,
        )
        .iter()
        .map(|message| message.tokens.total())
        .sum()
    }

    /// `codex exec` writes a rollout of every run; a `tokens headless codex`
    /// capture of the same run, and every copy of that capture, must not be
    /// counted on top of it. Without the rollout, the capture counts once.
    #[test]
    #[serial_test::serial]
    fn test_exec_captures_count_once_beside_their_rollout() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();
        let codex_home = home.join("codex-home");
        let headless = home.join("headless");
        write_exec_capture(&headless.join("codex"), "codex-a.jsonl");
        write_exec_capture(&headless.join("codex"), "codex-b.jsonl");

        let mut env = crate::paths::test_env::EnvGuard::capture(&[
            "CODEX_HOME",
            "TOKENS_EXTRA_DIRS",
            "TOKENS_HEADLESS_DIR",
        ]);
        env.set("CODEX_HOME", &codex_home);
        env.set("TOKENS_HEADLESS_DIR", &headless);
        env.remove("TOKENS_EXTRA_DIRS");

        // Captures only: the two copies are one run.
        std::fs::create_dir_all(&codex_home).unwrap();
        assert_eq!(codex_totals(home), 20_831);

        // With the rollout, the rollout is the record and the captures yield.
        write_exec_rollout(&codex_home);
        assert_eq!(codex_totals(home), 20_831);
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_cli_auth_codex_rollouts_are_owned_once_across_parse_lanes() {
        // Older OpenClaw versions used a per-profile Codex CLI auth home and
        // stamped `codex_exec`/`exec` instead of OpenClaw on its rollouts.
        // The agent-owned path, not that metadata, must decide ownership.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let codex_home = home.join(".openclaw/agents/main/agent/cli-auth/codex/default");
        let sessions = codex_home.join("sessions/2026/08/30");
        let archived_sessions = codex_home.join("archived_sessions/2026/08/30");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archived_sessions).unwrap();
        let rollout = sessions.join(format!(
            "rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}.jsonl"
        ));
        let rollout_body = openclaw_codex_rollout_with_turns(
            OPENCLAW_CODEX_THREAD,
            "codex_exec",
            &[("turn-1", OPENCLAW_CODEX_TURN_1)],
        )
        .replace(r#""source":"cli""#, r#""source":"exec""#);
        std::fs::write(&rollout, &rollout_body).unwrap();
        // Codex archives can duplicate a live rollout. The shared OpenClaw
        // dedup must keep one copy after both locations are classified alike.
        std::fs::write(
            archived_sessions.join(rollout.file_name().unwrap()),
            &rollout_body,
        )
        .unwrap();
        std::fs::write(codex_home.join("history.jsonl"), "not a rollout\n").unwrap();

        let mut env = crate::paths::test_env::EnvGuard::capture(&[
            "CODEX_HOME",
            "TOKENS_EXTRA_DIRS",
            "TOKENS_HEADLESS_DIR",
        ]);
        env.remove("CODEX_HOME");
        env.remove("TOKENS_EXTRA_DIRS");
        env.remove("TOKENS_HEADLESS_DIR");

        let both = ["codex".to_string(), "openclaw".to_string()];
        let expected = vec![
            (
                "openclaw".to_string(),
                OPENCLAW_CODEX_THREAD.to_string(),
                300,
                700,
                50,
            ),
            (
                "openclaw".to_string(),
                OPENCLAW_CODEX_THREAD.to_string(),
                400,
                800,
                300,
            ),
        ];
        // With the default Codex home, this can only reach the parser through
        // OpenClaw's agents-root walk; it must not depend on CODEX_HOME overlap.
        let default_home = parse_all_messages_with_pricing_with_cache_policy(
            home.to_str().unwrap(),
            &both,
            None,
            true,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::Persistent,
        );
        assert_eq!(openclaw_usage_by_client_session(&default_home), expected);

        env.set("CODEX_HOME", &codex_home);
        let cold = parse_all_messages_with_pricing_with_cache_policy(
            home.to_str().unwrap(),
            &both,
            None,
            true,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::Persistent,
        );
        assert_eq!(openclaw_usage_by_client_session(&cold), expected);
        let warm = parse_all_messages_with_pricing_with_cache_policy(
            home.to_str().unwrap(),
            &both,
            None,
            true,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::Persistent,
        );
        assert_eq!(openclaw_usage_by_client_session(&warm), expected);

        // With OpenClaw absent, a user-selected CODEX_HOME remains Codex's.
        let codex_only = parse_all_messages_with_pricing_with_cache_policy(
            home.to_str().unwrap(),
            &["codex".to_string()],
            None,
            true,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::Persistent,
        );
        assert_eq!(codex_only.len(), 2);
        assert!(codex_only.iter().all(|message| message.client == "codex"));
    }

    #[test]
    #[serial_test::serial]
    fn test_synthetic_request_keeps_codex_usage_a_synthetic_gateway_served() {
        // `--client synthetic` keeps whatever any client routed through a
        // synthetic gateway; the flush filter is where that is decided, and
        // Codex usage has to reach it whether or not codex was named too.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();

        let codex_dir = home.join(".codex/sessions/2026/08/30");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join(format!(
                "rollout-2026-08-30T10-00-00-{OPENCLAW_CODEX_THREAD}.jsonl"
            )),
            openclaw_codex_rollout_with_turns(
                OPENCLAW_CODEX_THREAD,
                "codex-tui",
                &[("turn-1", OPENCLAW_CODEX_TURN_1)],
            )
            .replace(
                r#""model_provider":"openai""#,
                r#""model_provider":"synthetic""#,
            ),
        )
        .unwrap();
        std::fs::write(
            codex_dir
                .join("rollout-2026-08-30T11-00-00-11111111-2222-3333-4444-555555555555.jsonl"),
            openclaw_codex_rollout_with_turns(
                "11111111-2222-3333-4444-555555555555",
                "codex-tui",
                &[("turn-1", &[(10, 0, 5)])],
            ),
        )
        .unwrap();

        let synthetic = ["synthetic".to_string()];
        let messages = parse_all_messages_with_pricing(home.to_str().unwrap(), &synthetic, None);
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(messages.iter().all(|message| message.client == "codex"));
        assert!(messages.iter().all(|message| message.tokens.input >= 300));
    }

    #[test]
    #[serial_test::serial]
    fn test_openclaw_store_read_partway_is_reported_but_not_cached() {
        // A store whose read stops partway (the file is cut off under a table
        // spanning many pages) contributes the rows it yielded to this scan,
        // but no cache entry: cached, that prefix would be served as the
        // store on every warm scan until the file happened to change.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = source_home.path();
        let db_path = home.join(".openclaw/agents/main/agent/openclaw-agent.sqlite");
        let identity = message_cache::CacheIdentity::for_client(ClientId::OpenClaw);

        let seed = |sessions: i64| {
            use sessions::openclaw::test_fixtures::{
                create_agent_db, header_event, insert_event, insert_session_window,
            };
            let _ = std::fs::remove_file(&db_path);
            let conn = create_agent_db(&db_path);
            for index in 0..sessions {
                let session = format!("sess-{index:04}");
                insert_session_window(
                    &conn,
                    &session,
                    Some("anthropic"),
                    Some("claude-opus-4-6"),
                    None,
                );
                insert_event(&conn, &session, 0, &header_event(&session), 1);
                insert_event(
                    &conn,
                    &session,
                    1,
                    &openclaw_assistant_event(
                        &format!("a{index:04}"),
                        10,
                        5,
                        1_756_548_000_000 + index,
                    ),
                    1_756_548_000_000 + index,
                );
            }
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            drop(conn);
        };

        seed(400);
        let size = std::fs::metadata(&db_path).unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&db_path)
            .unwrap()
            .set_len(size / 3)
            .unwrap();
        let partial = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert!(partial.len() < 400, "{}", partial.len());
        let cache = message_cache::SourceMessageCache::load();
        assert!(
            cache.take(identity, &db_path).is_none(),
            "a store read partway must not be cached"
        );
        drop(cache);

        // An intact store is.
        seed(4);
        let complete = parse_all_messages_with_pricing(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            None,
        );
        assert_eq!(complete.len(), 4);
        let cache = message_cache::SourceMessageCache::load();
        assert!(cache.take(identity, &db_path).is_some());
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_dedups_across_channel_suffixed_opencode_dbs() {
        // Regression guard: a session that appears in both `opencode.db` and
        // `opencode-<channel>.db` (e.g. the user switches channels mid-session)
        // must only be counted once.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let db_dir = source_home.path().join(".local/share/opencode");
            std::fs::create_dir_all(&db_dir).unwrap();

            let schema = "PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE message (
                     id TEXT PRIMARY KEY,
                     session_id TEXT NOT NULL,
                     data TEXT NOT NULL
                 );";
            let row = |input: u64, ts: u64| {
                format!(
                    r#"{{
                        "role": "assistant",
                        "modelID": "claude-sonnet-4",
                        "providerID": "anthropic",
                        "tokens": {{ "input": {input}, "output": 10, "reasoning": 0, "cache": {{ "read": 0, "write": 0 }} }},
                        "time": {{ "created": {ts}.0 }}
                    }}"#
                )
            };

            let default_db = db_dir.join("opencode.db");
            let conn = rusqlite::Connection::open(&default_db).unwrap();
            conn.execute_batch(schema).unwrap();
            conn.execute(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    "shared-msg",
                    "session-shared",
                    row(100, 1_700_000_000_000u64)
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    "latest-only",
                    "session-latest",
                    row(200, 1_700_000_001_000u64)
                ],
            )
            .unwrap();
            drop(conn);

            let stable_db = db_dir.join("opencode-stable.db");
            let conn = rusqlite::Connection::open(&stable_db).unwrap();
            conn.execute_batch(schema).unwrap();
            conn.execute(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    "shared-msg",
                    "session-shared",
                    row(100, 1_700_000_000_000u64)
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    "stable-only",
                    "session-stable",
                    row(300, 1_700_000_002_000u64)
                ],
            )
            .unwrap();
            drop(conn);

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );
            assert_eq!(
                messages.len(),
                3,
                "expected 3 unique messages (shared + latest-only + stable-only), got {}",
                messages.len()
            );
            let mut ids: Vec<String> = messages
                .iter()
                .filter_map(|m| m.dedup_key.clone())
                .collect();
            ids.sort();
            assert_eq!(ids, vec!["latest-only", "shared-msg", "stable-only"]);

            let messages_warm = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );
            assert_eq!(
                messages_warm.len(),
                3,
                "warm cache must also dedup shared message across channel dbs"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_opencode_sqlite_deduplicates_forked_history() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let db_dir = source_home.path().join(".local/share/opencode");
            std::fs::create_dir_all(&db_dir).unwrap();
            let db_path = db_dir.join("opencode.db");
            let conn = create_opencode_sqlite_db(&db_path);

            let msg_a = build_opencode_sqlite_payload(
                1_700_000_000_000.0,
                1_700_000_000_500.0,
                100,
                50,
                0,
                10,
                5,
                0.01,
            );
            let msg_b = build_opencode_sqlite_payload(
                1_700_000_001_000.0,
                1_700_000_001_500.0,
                200,
                80,
                10,
                20,
                0,
                0.02,
            );
            let msg_c = build_opencode_sqlite_payload(
                1_700_000_002_000.0,
                1_700_000_002_500.0,
                300,
                120,
                15,
                0,
                0,
                0.03,
            );

            for (id, session_id, payload) in [
                ("root_a", "root", msg_a.as_str()),
                ("root_b", "root", msg_b.as_str()),
                ("fork_a_copy", "fork", msg_a.as_str()),
                ("fork_b_copy", "fork", msg_b.as_str()),
                ("fork_c_new", "fork", msg_c.as_str()),
            ] {
                conn.execute(
                    "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                    rusqlite::params![id, session_id, payload],
                )
                .unwrap();
            }
            drop(conn);

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );

            assert_eq!(messages.len(), 3);
            assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 600);
            assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 250);
            assert_eq!(messages.iter().map(|m| m.cost).sum::<f64>(), 0.06);
        }
    }

    #[test]
    fn test_opencode_json_superseded_by_sqlite_matches_on_message_id() {
        let mut sqlite_locations: HashMap<String, HashSet<String>> = HashMap::new();
        sqlite_locations.insert(
            "ses_1".to_string(),
            HashSet::from(["msg_migrated".to_string()]),
        );

        // The legacy file is named after the message id the migration copied
        // into SQLite, so the duplicate is recognizable from the path alone.
        assert!(opencode_json_superseded_by_sqlite(
            std::path::Path::new("/s/storage/message/ses_1/msg_migrated.json"),
            &sqlite_locations
        ));

        // A file the migration never reached has no row to shadow it.
        assert!(!opencode_json_superseded_by_sqlite(
            std::path::Path::new("/s/storage/message/ses_1/msg_unmigrated.json"),
            &sqlite_locations
        ));

        // A stem is not globally unique. Another session's id-less file must
        // be parsed and receive its path-scoped fallback instead of being
        // discarded by the migration fast path.
        assert!(!opencode_json_superseded_by_sqlite(
            std::path::Path::new("/s/storage/message/ses_2/msg_migrated.json"),
            &sqlite_locations
        ));

        // Without any SQLite db every file has to be read.
        assert!(!opencode_json_superseded_by_sqlite(
            std::path::Path::new("/s/storage/message/ses_1/msg_migrated.json"),
            &HashMap::new()
        ));

        // Neither coordinate may be borrowed from a different path level.
        assert!(!opencode_json_superseded_by_sqlite(
            std::path::Path::new("/s/storage/message/msg_migrated/other.json"),
            &sqlite_locations
        ));
    }

    /// Writes an opencode install whose SQLite db holds `migrated`, alongside a
    /// legacy JSON tree holding the same message plus one the migration never
    /// reached. Returns (migrated tokens, unmigrated tokens) as (input, output).
    fn write_opencode_partially_migrated_fixture(source_home: &std::path::Path) {
        let db_dir = source_home.join(".local/share/opencode");
        std::fs::create_dir_all(&db_dir).unwrap();
        let conn = create_opencode_sqlite_db(&db_dir.join("opencode.db"));
        conn.execute(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                "msg_migrated",
                "ses_1",
                build_opencode_sqlite_payload(
                    1_700_000_000_000.0,
                    1_700_000_000_500.0,
                    100,
                    50,
                    0,
                    10,
                    5,
                    0.01,
                )
            ],
        )
        .unwrap();
        drop(conn);

        let message_dir = source_home.join(".local/share/opencode/storage/message/ses_1");
        std::fs::create_dir_all(&message_dir).unwrap();

        // Left behind by the migration: the same message the db already has.
        std::fs::write(
            message_dir.join("msg_migrated.json"),
            r#"{"id":"msg_migrated","sessionID":"ses_1","role":"assistant","modelID":"claude-sonnet-4","providerID":"anthropic","cost":0.01,"tokens":{"input":100,"output":50,"reasoning":0,"cache":{"read":10,"write":5}},"time":{"created":1700000000000}}"#,
        )
        .unwrap();

        // Never migrated, so this one is only available as JSON.
        std::fs::write(
            message_dir.join("msg_unmigrated.json"),
            r#"{"id":"msg_unmigrated","sessionID":"ses_1","role":"assistant","modelID":"claude-sonnet-4","providerID":"anthropic","cost":0.02,"tokens":{"input":7,"output":3,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1700000001000}}"#,
        )
        .unwrap();
    }

    /// SQLite holds one globally identified message. Two different legacy
    /// sessions reuse that id as a local filename but omit the embedded id,
    /// while a third JSON file carries the real embedded id and is a true
    /// duplicate of SQLite.
    fn write_opencode_idless_collision_fixture(source_home: &std::path::Path) {
        let db_dir = source_home.join(".local/share/opencode");
        std::fs::create_dir_all(&db_dir).unwrap();
        let conn = create_opencode_sqlite_db(&db_dir.join("opencode.db"));
        conn.execute(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                "shared-id",
                "sqlite-session",
                build_opencode_sqlite_payload(
                    1_700_000_000_000.0,
                    1_700_000_000_500.0,
                    100,
                    10,
                    0,
                    0,
                    0,
                    0.01,
                )
            ],
        )
        .unwrap();
        drop(conn);

        let root = source_home.join(".local/share/opencode/storage/message");
        for (session, input) in [("legacy-a", 7), ("legacy-b", 11)] {
            let dir = root.join(session);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("shared-id.json"),
                format!(
                    r#"{{"sessionID":"{session}","role":"assistant","modelID":"claude-sonnet-4","providerID":"anthropic","tokens":{{"input":{input},"output":1,"reasoning":0,"cache":{{"read":0,"write":0}}}},"time":{{"created":1700000001000}}}}"#
                ),
            )
            .unwrap();
        }

        let embedded_dir = root.join("legacy-embedded-copy");
        std::fs::create_dir_all(&embedded_dir).unwrap();
        std::fs::write(
            embedded_dir.join("different-filename.json"),
            r#"{"id":"shared-id","sessionID":"legacy-embedded-copy","role":"assistant","modelID":"claude-sonnet-4","providerID":"anthropic","tokens":{"input":100,"output":10,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1700000000000}}"#,
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_keeps_same_named_idless_opencode_files() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        write_opencode_idless_collision_fixture(source_home.path());

        for pass in ["cold", "warm"] {
            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["opencode".to_string()],
                None,
            );

            assert_eq!(messages.len(), 3, "{pass} cache pass");
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                118,
                "{pass} cache pass"
            );
            let keys: HashSet<&str> = messages
                .iter()
                .filter_map(|message| message.dedup_key.as_deref())
                .collect();
            assert!(keys.contains("shared-id"), "{pass} cache pass");
            assert_eq!(
                keys.iter()
                    .filter(|key| key.starts_with("legacy-json-path:"))
                    .count(),
                2,
                "{pass} cache pass"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_keeps_unmigrated_opencode_json_when_skipping_migrated() {
        // Skipping migrated legacy files (#1209) must not drop the ones the
        // migration never reached: the db copy and the JSON-only copy both
        // have to survive, exactly once each.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        write_opencode_partially_migrated_fixture(source_home.path());

        let messages = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["opencode".to_string()],
            None,
        );

        assert_eq!(messages.len(), 2);
        assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 107);
        assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 53);
        assert!(messages
            .iter()
            .any(|m| m.dedup_key.as_deref() == Some("msg_migrated")));
        assert!(messages
            .iter()
            .any(|m| m.dedup_key.as_deref() == Some("msg_unmigrated")));
    }

    fn write_codex_forked_history_fixture(source_home: &std::path::Path) {
        let codex_dir = source_home.join(".codex/sessions");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("parent.jsonl"),
            concat!(
                r#"{"timestamp":"2026-04-30T10:00:00Z","type":"session_meta","payload":{"id":"parent-session","source":"interactive","model_provider":"openai","cwd":"/Users/alice/root"}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T10:00:01Z","type":"turn_context","payload":{"model":"gpt-5.2"}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":50,"cached_input_tokens":10,"output_tokens":15,"total_tokens":65},"last_token_usage":{"input_tokens":50,"cached_input_tokens":10,"output_tokens":15,"total_tokens":65}}}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T10:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30,"total_tokens":130},"last_token_usage":{"input_tokens":50,"cached_input_tokens":10,"output_tokens":15,"total_tokens":65}}}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            codex_dir.join("fork.jsonl"),
            concat!(
                r#"{"timestamp":"2026-04-30T10:01:00Z","type":"session_meta","payload":{"id":"fork-session","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent-session","depth":1}}},"model_provider":"openai","cwd":"/Users/alice/root-worktree"}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T10:01:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30,"total_tokens":130},"last_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30,"total_tokens":130}}}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T10:01:02Z","type":"turn_context","payload":{"model":"gpt-5.2"}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T10:01:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":50,"cached_input_tokens":10,"output_tokens":15,"total_tokens":65},"last_token_usage":{"input_tokens":50,"cached_input_tokens":10,"output_tokens":15,"total_tokens":65}}}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T10:01:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30,"total_tokens":130},"last_token_usage":{"input_tokens":50,"cached_input_tokens":10,"output_tokens":15,"total_tokens":65}}}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T10:01:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":110,"cached_input_tokens":22,"output_tokens":33,"total_tokens":143},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3,"total_tokens":13}}}}"#,
                "\n"
            ),
        )
        .unwrap();
    }

    fn write_codex_parent_replay_fixture(source_home: &std::path::Path) {
        let codex_dir = source_home.join(".codex/sessions");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("parent.jsonl"),
            concat!(
                r#"{"timestamp":"2026-05-24T20:00:00Z","type":"session_meta","payload":{"id":"019e5b00-0000-7000-8000-000000000001","source":"vscode","model_provider":"openai","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-05-24T20:00:01Z","type":"turn_context","payload":{"turn_id":"019e5b00-0001-7000-8000-000000000001","model":"gpt-5.5","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-05-24T20:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110},"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#,
                "\n",
                r#"{"timestamp":"2026-05-24T20:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":130,"output_tokens":13,"total_tokens":143},"last_token_usage":{"input_tokens":30,"output_tokens":3,"total_tokens":33}}}}"#,
                "\n"
            ),
        )
        .unwrap();

        for (filename, child_id, child_turn_id, timestamp) in [
            (
                "child-a.jsonl",
                "019e5c03-1e99-7000-8000-000000000001",
                "019e5c03-6425-7000-8000-000000000001",
                "2026-05-24T21:00:00Z",
            ),
            (
                "child-b.jsonl",
                "019e5c04-1e99-7000-8000-000000000001",
                "019e5c04-6425-7000-8000-000000000001",
                "2026-05-24T22:00:00Z",
            ),
        ] {
            std::fs::write(
                codex_dir.join(filename),
                format!(
                    concat!(
                        r#"{{"timestamp":"{timestamp}","type":"session_meta","payload":{{"id":"{child_id}","forked_from_id":"019e5b00-0000-7000-8000-000000000001","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"019e5b00-0000-7000-8000-000000000001","depth":1}}}}}},"model_provider":"openai","agent_nickname":"worker","cwd":"/repo"}}}}"#,
                        "\n",
                        r#"{{"timestamp":"{timestamp}","type":"session_meta","payload":{{"id":"019e5b00-0000-7000-8000-000000000001","source":"vscode","model_provider":"openai","cwd":"/repo"}}}}"#,
                        "\n",
                        r#"{{"timestamp":"{timestamp}","type":"turn_context","payload":{{"turn_id":"019e5b00-0001-7000-8000-000000000001","model":"gpt-5.5","cwd":"/repo"}}}}"#,
                        "\n",
                        r#"{{"timestamp":"{timestamp}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":100,"output_tokens":10,"total_tokens":110}},"last_token_usage":{{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}}}}}"#,
                        "\n",
                        r#"{{"timestamp":"{timestamp}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":130,"output_tokens":13,"total_tokens":143}},"last_token_usage":{{"input_tokens":30,"output_tokens":3,"total_tokens":33}}}}}}}}"#,
                        "\n",
                        r#"{{"timestamp":"{timestamp}","type":"event_msg","payload":{{"type":"task_started","turn_id":"{child_turn_id}"}}}}"#,
                        "\n",
                        r#"{{"timestamp":"{timestamp}","type":"turn_context","payload":{{"turn_id":"{child_turn_id}","model":"gpt-5.5","cwd":"/repo"}}}}"#,
                        "\n",
                        r#"{{"timestamp":"{timestamp}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":140,"output_tokens":14,"total_tokens":154}},"last_token_usage":{{"input_tokens":10,"output_tokens":1,"total_tokens":11}}}}}}}}"#,
                        "\n",
                    ),
                    timestamp = timestamp,
                    child_id = child_id,
                    child_turn_id = child_turn_id,
                ),
            )
            .unwrap();
        }
    }

    fn write_codex_user_fork_replay_fixture(source_home: &std::path::Path) {
        let sessions_dir = source_home.join(".codex/sessions/2026/01/02");
        let archived_dir = source_home.join(".codex/archived_sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&archived_dir).unwrap();

        std::fs::write(
            archived_dir.join("rollout-2026-01-02T03-04-05-11111111-1111-7111-8111-111111111111.jsonl"),
            concat!(
                r#"{"timestamp":"2026-01-02T03:04:05Z","type":"session_meta","payload":{"id":"11111111-1111-7111-8111-111111111111","source":"vscode","thread_source":"user","model_provider":"openai","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:04:06Z","type":"turn_context","payload":{"turn_id":"11111111-3333-7333-8333-333333333333","model":"gpt-5.5","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:04:07Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100,"total_tokens":1100},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100,"total_tokens":1100}}}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:04:08Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200,"cached_input_tokens":450,"output_tokens":120,"total_tokens":1320},"last_token_usage":{"input_tokens":200,"cached_input_tokens":50,"output_tokens":20,"total_tokens":220}}}}"#,
                "\n"
            ),
        )
        .unwrap();

        std::fs::write(
            sessions_dir.join("rollout-2026-01-02T03-10-00-22222222-2222-7222-8222-222222222222.jsonl"),
            concat!(
                r#"{"timestamp":"2026-01-02T03:10:00Z","type":"session_meta","payload":{"id":"22222222-2222-7222-8222-222222222222","forked_from_id":"11111111-1111-7111-8111-111111111111","source":"vscode","thread_source":"user","model_provider":"openai","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:10:00Z","type":"session_meta","payload":{"id":"11111111-1111-7111-8111-111111111111","source":"vscode","thread_source":"user","model_provider":"openai","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:10:00Z","type":"turn_context","payload":{"turn_id":"11111111-3333-7333-8333-333333333333","model":"gpt-5.5","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:10:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100,"total_tokens":1100},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100,"total_tokens":1100}}}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:10:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200,"cached_input_tokens":450,"output_tokens":120,"total_tokens":1320},"last_token_usage":{"input_tokens":200,"cached_input_tokens":50,"output_tokens":20,"total_tokens":220}}}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:10:30Z","type":"turn_context","payload":{"turn_id":"22222222-4444-7444-8444-444444444444","model":"gpt-5.5","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:10:30Z","type":"session_meta","payload":{"id":"22222222-2222-7222-8222-222222222222","forked_from_id":"11111111-1111-7111-8111-111111111111","source":"vscode","thread_source":"user","model_provider":"openai","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-02T03:10:53Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1500,"cached_input_tokens":500,"output_tokens":150,"total_tokens":1650},"last_token_usage":{"input_tokens":300,"cached_input_tokens":50,"output_tokens":30,"total_tokens":330}}}}"#,
                "\n"
            ),
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_codex_deduplicates_forked_history() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            write_codex_forked_history_fixture(source_home.path());

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(messages.len(), 3);
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                88
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.cache_read)
                    .sum::<i64>(),
                22
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.output)
                    .sum::<i64>(),
                33
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_codex_keeps_user_fork_own_turn() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            write_codex_user_fork_replay_fixture(source_home.path());

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            let session_ids: HashSet<_> = messages
                .iter()
                .map(|message| message.session_id.as_str())
                .collect();
            assert!(session_ids
                .contains("rollout-2026-01-02T03-10-00-22222222-2222-7222-8222-222222222222"));
            assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 1000);
            assert_eq!(
                messages.iter().map(|m| m.tokens.cache_read).sum::<i64>(),
                500
            );
            assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 150);
        }
    }

    /// Regression fixture for issue #779: Codex CLI moves aged sessions from
    /// `~/.codex/sessions/` into a sibling `~/.codex/archived_sessions/`
    /// directory. Three distinct scenarios are covered here:
    /// - `live-only`: a session that only ever lived in `sessions/`.
    /// - `archived-only`: a session that only exists in `archived_sessions/`
    ///   (the case the collector was previously blind to, causing the
    ///   undercount reported in #779).
    /// - `shared`: the same upstream session content present in *both*
    ///   directories at once (e.g. mid-archive), which must be counted once,
    ///   not twice.
    fn write_codex_sessions_and_archived_sessions_fixture(source_home: &std::path::Path) {
        let sessions_dir = source_home.join(".codex/sessions");
        let archived_dir = source_home.join(".codex/archived_sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&archived_dir).unwrap();

        std::fs::write(
            sessions_dir.join("live-only.jsonl"),
            concat!(
                r#"{"timestamp":"2026-06-25T10:00:00Z","type":"session_meta","payload":{"id":"33333333-3333-7333-8333-333333333333","source":"interactive","model_provider":"openai","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-06-25T10:00:01Z","type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
                "\n",
                r#"{"timestamp":"2026-06-25T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":50,"output_tokens":5,"total_tokens":55},"last_token_usage":{"input_tokens":50,"output_tokens":5,"total_tokens":55}}}}"#,
                "\n"
            ),
        )
        .unwrap();

        std::fs::write(
            archived_dir.join("archived-only.jsonl"),
            concat!(
                r#"{"timestamp":"2026-06-20T09:00:00Z","type":"session_meta","payload":{"id":"44444444-4444-7444-8444-444444444444","source":"interactive","model_provider":"openai","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-06-20T09:00:01Z","type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
                "\n",
                r#"{"timestamp":"2026-06-20T09:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":70,"output_tokens":7,"total_tokens":77},"last_token_usage":{"input_tokens":70,"output_tokens":7,"total_tokens":77}}}}"#,
                "\n"
            ),
        )
        .unwrap();

        let shared_content = concat!(
            r#"{"timestamp":"2026-06-22T08:00:00Z","type":"session_meta","payload":{"id":"55555555-5555-7555-8555-555555555555","source":"interactive","model_provider":"openai","cwd":"/repo"}}"#,
            "\n",
            r#"{"timestamp":"2026-06-22T08:00:01Z","type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
            "\n",
            r#"{"timestamp":"2026-06-22T08:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30,"output_tokens":3,"total_tokens":33},"last_token_usage":{"input_tokens":30,"output_tokens":3,"total_tokens":33}}}}"#,
            "\n"
        );
        std::fs::write(
            sessions_dir.join("shared-in-sessions.jsonl"),
            shared_content,
        )
        .unwrap();
        std::fs::write(
            archived_dir.join("shared-in-archived.jsonl"),
            shared_content,
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_codex_scans_archived_sessions_without_double_counting()
    {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            write_codex_sessions_and_archived_sessions_fixture(source_home.path());

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            // live-only + archived-only + shared (counted once, not twice).
            assert_eq!(
                messages.len(),
                3,
                "archived_sessions must be scanned (live-only + archived-only), and a session \
                 present in both sessions/ and archived_sessions/ must be deduplicated to one \
                 message, not counted twice"
            );

            let session_ids: HashSet<_> = messages
                .iter()
                .map(|message| message.session_id.as_str())
                .collect();
            assert!(session_ids.contains("live-only"));
            assert!(
                session_ids.contains("archived-only"),
                "archived_sessions/archived-only.jsonl must be scanned and parsed"
            );

            // 50 (live-only) + 70 (archived-only) + 30 (shared, once) = 150.
            assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 150);
            // 5 (live-only) + 7 (archived-only) + 3 (shared, once) = 15.
            assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 15);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_codex_deduplicates_parent_replay_across_forks() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            write_codex_parent_replay_fixture(source_home.path());

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            // Both children announce distinct live turns after replay. Their
            // identical counters do not make those turns the same event.
            assert_eq!(messages.len(), 4);
            assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 150);
            assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 15);
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_orphan_forks_reconcile_siblings_nested_archives_and_restored_parent() {
        let cache_home = tempfile::tempdir().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = tempfile::tempdir().unwrap();
        write_codex_parent_replay_fixture(home.path());
        let dir = home.path().join(".codex/sessions");
        let parent = dir.join("parent.jsonl");
        let original = std::fs::read(&parent).unwrap();
        std::fs::remove_file(&parent).unwrap();

        // A grandchild carries the complete replay plus its parent's live turn.
        let replay = std::fs::read_to_string(dir.join("child-a.jsonl"))
            .unwrap()
            .replace("21:00:00Z", "23:00:00Z");
        let nested = format!(
            r#"{{"type":"session_meta","payload":{{"id":"019e5c05-0000-7000-8000-000000000001","forked_from_id":"019e5c03-1e99-7000-8000-000000000001"}}}}
{replay}{{"type":"turn_context","payload":{{"turn_id":"019e5c06-0000-7000-8000-000000000001","model":"gpt-5.5"}}}}
{{"timestamp":"2026-05-24T23:01:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":160,"output_tokens":16}},"last_token_usage":{{"input_tokens":20,"output_tokens":2}}}}}}}}
"#
        );
        std::fs::write(
            dir.join("nested.jsonl.zst"),
            zstd::stream::encode_all(nested.as_bytes(), 1).unwrap(),
        )
        .unwrap();
        let check = |expected_time: &str| {
            let messages = parse_all_messages_with_pricing(
                home.path().to_str().unwrap(),
                &["codex".into()],
                None,
            );
            assert_eq!(messages.len(), 5);
            assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 170);
            assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 17);
            let first = messages.iter().find(|m| m.tokens.input == 100).unwrap();
            assert_eq!(
                first.timestamp,
                chrono::DateTime::parse_from_rfc3339(expected_time)
                    .unwrap()
                    .timestamp_millis()
            );
            assert_eq!(first.model_id, "gpt-5.5");
        };
        check("2026-05-24T21:00:00Z");
        check("2026-05-24T21:00:00Z");
        std::fs::write(&parent, original).unwrap();
        check("2026-05-24T20:00:01Z");
        // Embedded thread metadata and turn ids distinguish the grandparent's
        // prefix even if the middle generation is also gone.
        std::fs::remove_file(dir.join("child-a.jsonl")).unwrap();
        check("2026-05-24T20:00:01Z");
        std::fs::remove_file(parent).unwrap();
        check("2026-05-24T22:00:00Z");
    }

    #[test]
    #[serial_test::serial]
    fn codex_orphan_prefers_replayed_increments_over_summary_and_skips_undated_rows() {
        let cache_home = tempfile::tempdir().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let home = tempfile::tempdir().unwrap();
        write_codex_forked_history_fixture(home.path());
        let dir = home.path().join(".codex/sessions");
        std::fs::remove_file(dir.join("parent.jsonl")).unwrap();
        std::fs::write(dir.join("undated.jsonl"), concat!(
            r#"{"type":"session_meta","payload":{"id":"child","forked_from_id":"absent"}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20},"last_token_usage":{"input_tokens":20}}}}"#, "\n",
            r#"{"timestamp":"2026-05-24T23:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30}}}}"#, "\n",
        )).unwrap();
        let messages =
            parse_all_messages_with_pricing(home.path().to_str().unwrap(), &["codex".into()], None);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 88);
        assert_eq!(
            messages.iter().map(|m| m.tokens.cache_read).sum::<i64>(),
            22
        );
        assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 33);
    }

    fn write_codex_twin_token_count_fixture(source_home: &std::path::Path) {
        // Single session with two turns whose `last_token_usage` deltas are
        // byte-identical but emitted at different timestamps. The fork-dedup
        // key includes the cumulative total, so both turns must survive even
        // when a user happens to send two turns producing the same per-turn
        // delta.
        let codex_dir = source_home.join(".codex/sessions");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("twin-deltas.jsonl"),
            concat!(
                r#"{"timestamp":"2026-04-30T11:00:00Z","type":"session_meta","payload":{"id":"twin-session","source":"interactive","model_provider":"openai","cwd":"/Users/alice/root"}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T11:00:01Z","type":"turn_context","payload":{"model":"gpt-5.2"}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T11:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                "\n",
                r#"{"timestamp":"2026-04-30T11:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20,"cached_input_tokens":4,"output_tokens":6},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                "\n"
            ),
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_with_pricing_codex_keeps_twin_token_counts_at_distinct_timestamps() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            write_codex_twin_token_count_fixture(source_home.path());

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(
                messages.len(),
                2,
                "two turns with identical token deltas at distinct timestamps must both survive dedup",
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                16,
                "input tokens normalize cache_read out of input: 2 turns × (10 - 2) = 16",
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.output)
                    .sum::<i64>(),
                6,
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.cache_read)
                    .sum::<i64>(),
                4,
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn magpie_resolves_codex_after_dedup_and_refreshes_without_rollout_changes() {
        let cache = tempfile::tempdir().unwrap();
        let _env = redirect_cache_home(cache.path());
        let home = tempfile::tempdir().unwrap();
        let dir = client_scan_root(home.path(), ClientId::Codex);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rollout = String::from(
            "{\"type\":\"turn_context\",\"payload\":{\"model\":\"group/auto-gpt-5\"}}\n",
        );
        for (i, id) in ["first", "second", "duplicate", "duplicate", "wrong-count"]
            .iter()
            .enumerate()
        {
            let total = (i + 1) * 100;
            let input = if *id == "wrong-count" { 99 } else { 100 };
            rollout.push_str(&format!(r#"{{"type":"token_usage_record","payload":{{"response_id":"{id}","usage":{{"input_tokens":{input},"output_tokens":10}}}}}}
{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{total}}},"last_token_usage":{{"input_tokens":100,"output_tokens":10}}}}}}}}
"#));
        }
        std::fs::write(dir.join("session.jsonl"), rollout).unwrap();
        let data = pricing::models_dev::parse_dataset(r#"{"openai":{"models":{
            "gpt-5":{"cost":{"input":2,"output":10},"experimental":{"modes":{"fast":{"provider":{"body":{"service_tier":"priority"}},"cost":{"input":4,"output":20}}}}},
            "gpt-5-mini":{"cost":{"input":1,"output":3}}
        }}}"#).unwrap();
        let prices = pricing::PricingService::new_with_custom_and_models_dev(
            Default::default(),
            Default::default(),
            Default::default(),
            data,
        );
        let scan = || {
            parse_all_messages_with_pricing(
                home.path().to_str().unwrap(),
                &["codex".into()],
                Some(&prices),
            )
        };
        let unresolved = scan();
        assert_eq!(unresolved.len(), 5);
        assert!(unresolved
            .iter()
            .all(|m| m.cost == 0.0 && m.route.is_none()));
        let ledger = home.path().join(".config/magpie/usage.jsonl");
        std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        let first = r#"{"agent":"codex","status":200,"response_id":"first","req":"group/auto-gpt-5","provider":"openai","model":"alias","served":"gpt-5","tier_served":"priority"}"#;
        let second = r#"{"agent":"codex","status":200,"response_id":"second","req":"group/auto-gpt-5","provider":"openai","model":"gpt-5-mini"}"#;
        std::fs::write(
            &ledger,
            format!(
                "{first}\n{second}\n{}\n{}\n",
                first.replace("first", "duplicate"),
                second.replace("second", "wrong-count")
            ),
        )
        .unwrap();
        let messages = scan();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0].model_id, "gpt-5");
        assert!((messages[0].cost - 0.0006).abs() < 1e-10);
        assert_eq!(messages[1].model_id, "gpt-5-mini");
        assert!((messages[1].cost - 0.00013).abs() < 1e-10);
        assert!(messages[2..]
            .iter()
            .all(|m| m.model_id == "group/auto-gpt-5" && m.cost == 0.0));
        let (priced, zeroed, _, _) = prepare_submission_pricing(messages.clone(), Some(&prices));
        assert_eq!((priced.len(), zeroed.len()), (2, 3));
        let days = crate::aggregator::aggregate_by_date(messages);
        assert_eq!(days[0].totals.tokens, 550);
        assert_eq!(days[0].clients.len(), 3);
        assert_eq!(
            days[0]
                .clients
                .iter()
                .filter(|c| c.routes.contains("group/auto-gpt-5"))
                .count(),
            2
        );
        std::fs::write(
            &ledger,
            format!(
                "{first}\n{first}\n{}\n",
                second.replace("\"status\"", "\"tier_served\":\"flex\",\"status\"")
            ),
        )
        .unwrap();
        let ambiguous = scan();
        assert!(ambiguous[0].route.is_none());
        assert_eq!(ambiguous[1].model_id, "gpt-5-mini");
        assert_eq!(ambiguous[1].cost, 0.0);
        assert!(prepare_submission_pricing(ambiguous, Some(&prices))
            .0
            .is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn test_codex_cache_reparses_from_zero_when_incremental_prefix_is_stale() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let fresh_cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let mut cache_env = redirect_cache_home(cache_home.path());

        {
            let codex_dir = client_scan_root(source_home.path(), ClientId::Codex);
            std::fs::create_dir_all(&codex_dir).unwrap();
            let path = codex_dir.join("session.jsonl");
            std::fs::write(
                &path,
                concat!(
                    r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                    "\n"
                ),
            )
            .unwrap();

            let initial_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            assert_eq!(initial_messages.len(), 1);
            assert_eq!(initial_messages[0].model_id, "gpt-5.4");
            assert!(message_cache::SourceMessageCache::load()
                .get(
                    message_cache::CacheIdentity::for_client(ClientId::Codex),
                    &path,
                )
                .and_then(|entry| entry.codex_incremental)
                .is_some());

            std::thread::sleep(std::time::Duration::from_millis(5));
            std::fs::write(
                &path,
                concat!(
                    r#"{"type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":15,"cached_input_tokens":3,"output_tokens":5},"last_token_usage":{"input_tokens":5,"cached_input_tokens":1,"output_tokens":2}}}}"#,
                    "\n"
                ),
            )
            .unwrap();

            let warm_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            point_cache_home(&mut cache_env, fresh_cache_home.path());
            let fresh_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(warm_messages, fresh_messages);
            assert_eq!(warm_messages.len(), 2);
            assert!(warm_messages
                .iter()
                .all(|message| message.model_id == "gpt-5.5"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_source_cache_keeps_untimestamped_rows_in_sync_after_append() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let fresh_cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let mut cache_env = redirect_cache_home(cache_home.path());

        {
            let codex_dir = source_home.path().join(".codex/sessions");
            std::fs::create_dir_all(&codex_dir).unwrap();
            let path = codex_dir.join("session.jsonl");
            std::fs::write(
                &path,
                concat!(
                    r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                    "\n"
                ),
            )
            .unwrap();

            let first_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            assert_eq!(first_messages.len(), 1);

            std::thread::sleep(std::time::Duration::from_millis(5));
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(
                concat!(
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":15,"cached_input_tokens":3,"output_tokens":5},"last_token_usage":{"input_tokens":5,"cached_input_tokens":1,"output_tokens":2}}}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .unwrap();
            file.flush().unwrap();

            let warm_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            point_cache_home(&mut cache_env, fresh_cache_home.path());
            let fresh_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(warm_messages, fresh_messages);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_source_cache_matches_cold_parse_after_malformed_json_append() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let fresh_cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let mut cache_env = redirect_cache_home(cache_home.path());

        {
            let codex_dir = source_home.path().join(".codex/sessions");
            std::fs::create_dir_all(&codex_dir).unwrap();
            let path = codex_dir.join("session.jsonl");
            std::fs::write(
                &path,
                concat!(
                    r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":999""#,
                    "\n"
                ),
            )
            .unwrap();

            let initial_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            assert_eq!(initial_messages.len(), 1);

            std::thread::sleep(std::time::Duration::from_millis(5));
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(
                concat!(
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":15,"cached_input_tokens":3,"output_tokens":5},"last_token_usage":{"input_tokens":5,"cached_input_tokens":1,"output_tokens":2}}}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .unwrap();
            file.flush().unwrap();

            let warm_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            assert!(message_cache::SourceMessageCache::load()
                .get(
                    message_cache::CacheIdentity::for_client(ClientId::Codex),
                    &path,
                )
                .is_none());

            point_cache_home(&mut cache_env, fresh_cache_home.path());
            let fresh_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(warm_messages, fresh_messages);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_exact_hit_codex_cache_repairs_fallback_timestamps_without_incremental_state() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let session_dir = source_home.path().join(".codex/sessions");
            std::fs::create_dir_all(&session_dir).unwrap();
            let path = session_dir.join("session.jsonl");
            std::fs::write(
                &path,
                concat!(
                    r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                    "\n"
                ),
            )
            .unwrap();

            let expected = crate::sessions::codex::parse_codex_file(&path);
            assert_eq!(expected.len(), 1);

            let fingerprint = message_cache::SourceFingerprint::from_path(&path).unwrap();
            let mut stale_message = expected[0].clone();
            stale_message.timestamp = 0;
            stale_message.date = "1900-01-01".to_string();

            let mut cache = message_cache::SourceMessageCache::default();
            cache.insert(message_cache::CachedSourceEntry::new(
                message_cache::CacheIdentity::for_client(ClientId::Codex),
                &path,
                fingerprint,
                vec![stale_message],
                vec![0],
                None,
            ));
            cache.save_if_dirty();

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(messages, expected);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_codex_cache_repairs_fallback_timestamps_after_source_mtime_change() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let fresh_cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let mut cache_env = redirect_cache_home(cache_home.path());

        {
            let session_dir = source_home.path().join(".codex/sessions");
            std::fs::create_dir_all(&session_dir).unwrap();
            let path = session_dir.join("session.jsonl");
            let contents = concat!(
                r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                "\n"
            );
            std::fs::write(&path, contents).unwrap();

            let initial_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            assert_eq!(initial_messages.len(), 1);

            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(&path, contents).unwrap();

            let warm_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            point_cache_home(&mut cache_env, fresh_cache_home.path());
            let fresh_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(warm_messages, fresh_messages);
            assert_ne!(warm_messages[0].timestamp, initial_messages[0].timestamp);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_full_log_parse_preserves_valid_messages_before_invalid_line_error() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let session_dir = source_home.path().join(".codex/sessions");
            std::fs::create_dir_all(&session_dir).unwrap();
            let path = session_dir.join("session.jsonl");

            let mut file = std::fs::File::create(&path).unwrap();
            file.write_all(
                concat!(
                    r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .unwrap();
            file.write_all(&[0xff, b'\n']).unwrap();
            file.flush().unwrap();

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].model_id, "gpt-5.4");

            let cache = message_cache::SourceMessageCache::load();
            assert!(cache
                .get(
                    message_cache::CacheIdentity::for_client(ClientId::Codex),
                    &path,
                )
                .is_none());
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_codex_cache_does_not_persist_unknown_before_later_turn_context() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let fresh_cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let mut cache_env = redirect_cache_home(cache_home.path());

        {
            let session_dir = client_scan_root(source_home.path(), ClientId::Codex);
            std::fs::create_dir_all(&session_dir).unwrap();
            let path = session_dir.join("session.jsonl");
            std::fs::write(
                &path,
                concat!(
                    r#"{"type":"session_meta","payload":{"source":"interactive","model_provider":"openai"}}"#,
                    "\n",
                    r#"{"timestamp":"2026-04-27T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                    "\n"
                ),
            )
            .unwrap();

            let initial_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            assert_eq!(initial_messages.len(), 1);
            assert_eq!(initial_messages[0].model_id, "unknown");
            assert!(message_cache::SourceMessageCache::load()
                .get(
                    message_cache::CacheIdentity::for_client(ClientId::Codex),
                    &path,
                )
                .is_none());

            std::thread::sleep(std::time::Duration::from_millis(5));
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(
                concat!(
                    r#"{"timestamp":"2026-04-27T10:00:04Z","type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .unwrap();
            file.flush().unwrap();

            let resumed_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            point_cache_home(&mut cache_env, fresh_cache_home.path());
            let fresh_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(resumed_messages, fresh_messages);
            assert_eq!(resumed_messages.len(), 1);
            assert_eq!(resumed_messages[0].model_id, "gpt-5.5");

            point_cache_home(&mut cache_env, cache_home.path());
            assert!(message_cache::SourceMessageCache::load()
                .get(
                    message_cache::CacheIdentity::for_client(ClientId::Codex),
                    &path,
                )
                .is_some());
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_codex_cache_skips_non_newline_terminated_resume_prefix() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let fresh_cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let mut cache_env = redirect_cache_home(cache_home.path());

        {
            let session_dir = source_home.path().join(".codex/sessions");
            std::fs::create_dir_all(&session_dir).unwrap();
            let path = session_dir.join("session.jsonl");
            std::fs::write(
                &path,
                concat!(
                    r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#
                ),
            )
            .unwrap();

            let initial_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );
            assert_eq!(initial_messages.len(), 1);
            assert!(message_cache::SourceMessageCache::load()
                .get(
                    message_cache::CacheIdentity::for_client(ClientId::Codex),
                    &path,
                )
                .is_none());

            std::thread::sleep(std::time::Duration::from_millis(5));
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(
                concat!(
                    "\n",
                    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":15,"cached_input_tokens":3,"output_tokens":5},"last_token_usage":{"input_tokens":5,"cached_input_tokens":1,"output_tokens":2}}}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .unwrap();
            file.flush().unwrap();

            let warm_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            point_cache_home(&mut cache_env, fresh_cache_home.path());
            let fresh_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
            );

            assert_eq!(warm_messages, fresh_messages);
            assert_eq!(warm_messages.len(), 2);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_source_cache_does_not_reuse_priced_cost_without_pricing_service() {
        let temp_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(temp_home.path());
        {
            let cursor_cache_dir = std::path::PathBuf::from(
                ClientId::Cursor
                    .data()
                    .resolve_path_with_env_strategy(&source_home.path().to_string_lossy(), false),
            );
            std::fs::create_dir_all(&cursor_cache_dir).unwrap();

            let csv = r#"Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
"2026-03-04T12:00:00.000Z","Included","Composer 1.5","No","1200","1000","5000","2000","8000","Included""#;
            std::fs::write(cursor_cache_dir.join("usage.csv"), csv).unwrap();

            let mut litellm = HashMap::new();
            litellm.insert(
                "Composer 1.5".into(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(0.001),
                    output_cost_per_token: Some(0.002),
                    cache_read_input_token_cost: Some(0.0005),
                    ..Default::default()
                },
            );
            let pricing = pricing::PricingService::new(litellm, HashMap::new());

            let repriced_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["cursor".to_string()],
                Some(&pricing),
            );
            assert_eq!(repriced_messages.len(), 1);
            assert!(repriced_messages[0].cost > 0.0);

            let cached_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["cursor".to_string()],
                None,
            );

            assert_eq!(cached_messages.len(), 1);
            assert_eq!(cached_messages[0].cost, 0.0);
        }
    }

    #[test]
    fn test_apply_pricing_if_available_keeps_existing_cost_without_pricing() {
        let mut msg = UnifiedMessage::new_with_agent(
            "roocode",
            "gpt-4o",
            "provider",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.42,
            Some("planner".to_string()),
        );

        apply_pricing_if_available(&mut msg, None);

        assert_eq!(msg.cost, 0.42);
    }

    #[test]
    fn strict_pricing_validation_accepts_covered_and_provider_reported_usage() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "covered-model".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.0),
                output_cost_per_token: Some(0.0),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let covered = UnifiedMessage::new(
            "synthetic",
            "covered-model",
            "openai",
            "covered",
            1_733_011_200_000,
            TokenBreakdown {
                input: 1,
                ..Default::default()
            },
            0.0,
        );
        let mut reported = UnifiedMessage::new(
            "synthetic",
            "unlisted-model",
            "provider",
            "reported",
            1_733_011_200_000,
            TokenBreakdown {
                output: 1,
                ..Default::default()
            },
            0.0,
        );
        reported.mark_provider_reported_cost();

        assert!(validate_priced_messages(&[covered, reported], Some(&pricing)).is_ok());
    }

    #[test]
    fn strict_pricing_validation_rejects_unpriced_token_usage() {
        let message = UnifiedMessage::new(
            "synthetic",
            "unlisted-model",
            "provider",
            "unpriced",
            1_733_011_200_000,
            TokenBreakdown {
                input: 1,
                ..Default::default()
            },
            0.0,
        );
        let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());

        let error = validate_priced_messages(&[message], Some(&pricing)).unwrap_err();
        assert!(error.contains("provider/unlisted-model"));
    }

    // Regression: #1013. The message used to repeat one entry per affected
    // message, so a real submission produced a ~290KB error that scrolled the
    // actionable model ids off screen.
    #[test]
    fn strict_pricing_validation_error_deduplicates_models_with_counts() {
        let unpriced = |model: &str, session: &str| {
            UnifiedMessage::new(
                "synthetic",
                model,
                "provider",
                session,
                1_733_011_200_000,
                TokenBreakdown {
                    input: 1,
                    ..Default::default()
                },
                0.0,
            )
        };
        let messages = vec![
            unpriced("repeated-model", "a"),
            unpriced("repeated-model", "b"),
            unpriced("repeated-model", "c"),
            unpriced("single-model", "d"),
        ];
        let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());

        let error = validate_priced_messages(&messages, Some(&pricing)).unwrap_err();

        assert_eq!(error.matches("provider/repeated-model").count(), 1);
        assert_eq!(error.matches("provider/single-model").count(), 1);
        assert!(
            error.contains("provider/repeated-model (x3)"),
            "repeated ids must carry an occurrence count: {error}"
        );
        assert!(
            !error.contains("provider/single-model (x"),
            "single occurrences must not be annotated: {error}"
        );
        assert!(
            error.find("provider/repeated-model") < error.find("provider/single-model"),
            "ids must keep first-seen order: {error}"
        );
    }

    #[test]
    fn submission_keeps_unpriced_tokens_and_marks_their_day_incomplete() {
        let message = UnifiedMessage::new(
            "opencode",
            "genuinely-unpriced-model",
            "unknown-provider",
            "unpriced",
            1_736_510_400_000,
            TokenBreakdown {
                input: 1,
                ..Default::default()
            },
            0.0,
        );
        // Populated but not covering this model: an empty service would instead
        // trip the "no pricing dataset loaded" guard, which is a different case.
        let pricing = pricing::PricingService::new(unrelated_litellm_dataset(), HashMap::new());

        let report = build_graph_from_messages(
            vec![message.clone()],
            Some(&pricing),
            GraphPricingRequirement::Lenient,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("reporting graphs should retain unpriced usage");
        let submission = build_graph_from_messages(
            vec![message],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("submission graphs should retain unpriced usage safely");

        assert_eq!(report.summary.total_tokens, 1);
        assert_eq!(submission.summary.total_tokens, 1);
        assert_eq!(submission.summary.total_cost, 0.0);
        assert_eq!(submission.contributions.len(), 1);
        assert_eq!(submission.incomplete_cost_dates.len(), 1);
        assert!(submission
            .incomplete_cost_dates
            .contains(&submission.contributions[0].date));
        assert_eq!(submission.unpriced_submission_usage.len(), 1);
        assert_eq!(
            submission.unpriced_submission_usage[0].model_id,
            "genuinely-unpriced-model"
        );
    }

    #[test]
    fn submission_cost_completeness_is_day_scoped_and_zeroes_unsafe_estimates() {
        let pricing = pricing::PricingService::new(unrelated_litellm_dataset(), HashMap::new());
        let mut unpriced = UnifiedMessage::new(
            "synthetic",
            "unlisted-model",
            "unknown",
            "unpriced-day",
            1_736_510_400_000,
            TokenBreakdown {
                input: 10,
                ..Default::default()
            },
            9.0,
        );
        unpriced.date = "2026-01-01".to_string();
        unpriced.mark_estimated_cost();

        let mut complete = UnifiedMessage::new(
            "opencode",
            "provider-priced",
            "anthropic",
            "complete-day",
            1_736_596_800_000,
            TokenBreakdown {
                input: 20,
                ..Default::default()
            },
            2.0,
        );
        complete.date = "2026-01-02".to_string();
        complete.mark_provider_reported_cost();

        let graph = build_graph_from_messages(
            vec![unpriced, complete],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("partial pricing should produce an honest incomplete payload");

        assert_eq!(graph.summary.total_tokens, 30);
        assert_eq!(graph.summary.total_cost, 2.0);
        assert_eq!(
            graph.incomplete_cost_dates,
            BTreeSet::from(["2026-01-01".to_string()])
        );
        let unpriced_day = graph
            .contributions
            .iter()
            .find(|day| day.date == "2026-01-01")
            .unwrap();
        assert_eq!(unpriced_day.totals.tokens, 10);
        assert_eq!(unpriced_day.totals.cost, 0.0);
        assert_eq!(unpriced_day.clients[0].cost, 0.0);
        let complete_day = graph
            .contributions
            .iter()
            .find(|day| day.date == "2026-01-02")
            .unwrap();
        assert_eq!(complete_day.totals.cost, 2.0);
    }

    /// A dataset that loaded successfully but prices an unrelated model.
    ///
    /// Tests asserting "this model is unpriced" must use this rather than an
    /// empty service: an empty service means *no dataset loaded*, which is a
    /// separate, fatal condition on the submission path.
    fn unrelated_litellm_dataset() -> HashMap<String, pricing::ModelPricing> {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gpt-4o".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(1e-6),
                output_cost_per_token: Some(2e-6),
                ..Default::default()
            },
        );
        litellm
    }

    #[test]
    fn submission_without_any_pricing_data_still_fails() {
        let message = UnifiedMessage::new(
            "opencode",
            "gpt-4o",
            "openai",
            "priced-if-data-loaded",
            1_736_510_400_000,
            TokenBreakdown {
                input: 1,
                ..Default::default()
            },
            0.0,
        );

        // `None` is unreachable from `generate_submission_graph`, which always
        // passes `Some(..)` because `PricingService::get_or_init` degrades every
        // failed source to an empty map rather than erroring. The reachable
        // shape of "no pricing dataset loaded" is a populated-with-nothing
        // service, so both must fail identically.
        let empty = pricing::PricingService::new(HashMap::new(), HashMap::new());
        for (label, pricing) in [
            ("no service at all", None),
            ("a service with no dataset", Some(&empty)),
        ] {
            let Err(error) = build_graph_from_messages(
                vec![message.clone()],
                pricing,
                GraphPricingRequirement::Submission,
                std::time::Instant::now(),
                &crate::bucket_tz::BucketTimezone::Local,
            ) else {
                panic!("submission must fail with {label}");
            };

            assert_eq!(error, "pricing data is unavailable for submission");
        }
    }

    /// A missing pricing dataset only matters if something needed pricing.
    /// Provider-reported costs are authoritative, so a batch made entirely of
    /// them must still submit during a total upstream outage.
    #[test]
    fn submission_without_pricing_data_still_accepts_provider_reported_usage() {
        let mut message = UnifiedMessage::new(
            "opencode",
            "some-model",
            "anthropic",
            "provider-reported",
            1_736_510_400_000,
            TokenBreakdown {
                input: 1_000,
                output: 500,
                ..Default::default()
            },
            0.05,
        );
        message.mark_provider_reported_cost();
        let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());

        let graph = build_graph_from_messages(
            vec![message],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("authoritative costs must not need a pricing dataset");

        assert_eq!(graph.summary.total_tokens, 1_500);
        assert!(graph.unpriced_submission_usage.is_empty());
    }

    #[test]
    fn submission_zeroes_unpriced_generic_gemini_default_and_keeps_priceable_usage() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gpt-4o".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(1e-6),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let mut generic = UnifiedMessage::new(
            "antigravity-cli",
            "gemini-default",
            "google",
            "generic",
            1_736_510_400_000,
            TokenBreakdown {
                input: 7,
                cache_read: 11,
                ..Default::default()
            },
            0.0,
        );
        generic.message_count = 7;
        let concrete = UnifiedMessage::new(
            "synthetic",
            "gpt-4o",
            "openai",
            "concrete",
            1_736_510_400_000,
            TokenBreakdown {
                input: 13,
                ..Default::default()
            },
            0.0,
        );

        let graph = build_graph_from_messages(
            vec![generic, concrete],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("generic routing label must not block fully priced submission usage");

        assert_eq!(graph.summary.total_tokens, 31);
        assert_eq!(graph.contributions[0].clients.len(), 2);
        assert!(graph.contributions[0]
            .clients
            .iter()
            .any(|client| client.model_id == "gpt-4o"));
        assert_eq!(graph.incomplete_cost_dates.len(), 1);
        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0],
            UnpricedSubmissionUsage {
                provider_id: "google".to_string(),
                model_id: "gemini-default".to_string(),
                message_count: 7,
                total_tokens: 18,
                reason: ROUTING_LABEL_UNPRICED_REASON,
            }
        );
    }

    #[test]
    fn submission_zeroes_unpriced_auto_routing_label() {
        // `auto` is the unknown-model label Kiro emits and the default-model
        // label Cursor/Copilot record in usage rows. A models.dev `morph/auto`
        // paid row exists, so before the resolver refused routing labels the
        // bare label resolved to it and slipped through submission at morph's
        // rates (#1062). The fixture quotes a cache-read rate precisely so the
        // pre-fix fallback covers all three populated buckets (7 input, 11
        // cache-read, 0 output) and submits the row — without it, the row
        // would fail coverage on the missing cache rate and the test would
        // pass even with the bug. The label must instead be zeroed with the
        // routing-label reason and an incomplete-cost marker.
        let mut models_dev = HashMap::new();
        models_dev.insert(
            "morph/auto".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(8.5e-7),
                output_cost_per_token: Some(1.55e-6),
                cache_read_input_token_cost: Some(1.6e-7),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new_with_custom_and_models_dev(
            pricing::custom::CustomPricing::default(),
            HashMap::new(),
            HashMap::new(),
            models_dev,
        );
        let mut auto = UnifiedMessage::new(
            "kiro",
            "auto",
            "amazon-bedrock",
            "generic",
            1_736_510_400_000,
            TokenBreakdown {
                input: 7,
                cache_read: 11,
                ..Default::default()
            },
            0.0,
        );
        auto.message_count = 7;

        let graph = build_graph_from_messages(
            vec![auto],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("routing label must not abort submission");

        assert_eq!(graph.summary.total_tokens, 18);
        assert_eq!(graph.incomplete_cost_dates.len(), 1);
        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0],
            UnpricedSubmissionUsage {
                provider_id: "amazon-bedrock".to_string(),
                model_id: "auto".to_string(),
                message_count: 7,
                total_tokens: 18,
                reason: ROUTING_LABEL_UNPRICED_REASON,
            }
        );
    }

    #[test]
    fn cursor_routing_label_with_provider_reported_cost_stays_priced() {
        // End-to-end guard for #1247. `is_routing_label` still refuses to price
        // the bare label `auto`, so the only thing keeping Cursor's plan-included
        // rows out of the unpriced bucket is the authoritative cost the parser
        // reads from `tokenUsage.totalCents`. If a future change stops marking
        // those rows provider-reported they fall straight through the branch
        // above: on a real 5,037-row export that was 515 rows and 65,785,639
        // tokens zeroed across 42 of 116 dates. Pricing is empty here on
        // purpose — nothing but the reported cost can rescue the row.
        let pricing = pricing::PricingService::new_with_custom_and_models_dev(
            pricing::custom::CustomPricing::default(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        let mut auto = UnifiedMessage::new(
            "cursor",
            "auto",
            "cursor",
            "b92fdbf1-36d4-4d78-bd5b-afcb939eab16",
            1_736_510_400_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                ..Default::default()
            },
            0.062,
        );
        auto.mark_provider_reported_cost();

        let graph = build_graph_from_messages(
            vec![auto],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("provider-reported routing label must not abort submission");

        assert!(
            graph.incomplete_cost_dates.is_empty(),
            "a provider-reported cost must not mark the date incomplete"
        );
        assert!(
            graph.unpriced_submission_usage.is_empty(),
            "a provider-reported cost must not land in the unpriced bucket"
        );
        assert_eq!(graph.summary.total_tokens, 15);
        assert!((graph.summary.total_cost - 0.062).abs() < 1e-9);
    }

    #[test]
    fn whitespace_padded_routing_label_is_classified_the_same_by_resolver_and_reason() {
        // `lookup::is_routing_label` trims before comparing, so the resolver
        // refuses to price ` auto `. The zeroing reason has to agree, or the
        // row is reported as having no model-to-price mapping while the reason
        // it is unpriced is that it names a router. Both paths now read the
        // same list, so a label added to `lookup::ROUTING_LABELS` cannot drift
        // out of the reason.
        assert_eq!(
            crate::pricing::lookup::is_routing_label(" auto "),
            is_generic_routing_label("amazon-bedrock", " auto "),
            "resolver and zeroing reason must classify a padded routing label alike"
        );

        // The models.dev `morph/auto` row is fully priced, so if the resolver
        // did not refuse the padded label the row would submit at Morph rates
        // (#1062) instead of reaching the zeroing path at all.
        let mut models_dev = HashMap::new();
        models_dev.insert(
            "morph/auto".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(8.5e-7),
                output_cost_per_token: Some(1.55e-6),
                cache_read_input_token_cost: Some(1.6e-7),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new_with_custom_and_models_dev(
            pricing::custom::CustomPricing::default(),
            HashMap::new(),
            HashMap::new(),
            models_dev,
        );
        let mut padded = UnifiedMessage::new(
            "kiro",
            " auto ",
            "amazon-bedrock",
            "generic",
            1_736_510_400_000,
            TokenBreakdown {
                input: 7,
                cache_read: 11,
                ..Default::default()
            },
            0.0,
        );
        padded.message_count = 7;

        let graph = build_graph_from_messages(
            vec![padded],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("routing label must not abort submission");

        assert_eq!(graph.summary.total_tokens, 18);
        assert_eq!(graph.incomplete_cost_dates.len(), 1);
        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0].reason, ROUTING_LABEL_UNPRICED_REASON,
            "padded routing label must report the routing-label reason"
        );
    }

    #[test]
    fn custom_priced_routing_label_reports_incomplete_pricing_not_missing_mapping() {
        // A `custom-pricing.json` entry for a routing label is the user
        // stating what their router actually costs them — the escape hatch
        // `ROUTING_LABELS` documents. Telling that user the label "has no
        // authoritative model-to-price mapping" contradicts the mapping they
        // just wrote. Here the custom entry quotes an input rate but no cache
        // rate, so the row still fails coverage; the reason must name the gap
        // that is actually fixable (the missing cache-read rate), not deny the
        // mapping exists.
        let mut custom_models = HashMap::new();
        custom_models.insert(
            "auto".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(3e-6),
                output_cost_per_token: Some(1.5e-5),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new_with_custom(
            pricing::custom::CustomPricing::from_models(custom_models),
            HashMap::new(),
            HashMap::new(),
        );
        let mut auto = UnifiedMessage::new(
            "kiro",
            "auto",
            "amazon-bedrock",
            "generic",
            1_736_510_400_000,
            TokenBreakdown {
                input: 7,
                cache_read: 11,
                ..Default::default()
            },
            0.0,
        );
        auto.message_count = 7;

        let graph = build_graph_from_messages(
            vec![auto],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("routing label must not abort submission");

        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0],
            UnpricedSubmissionUsage {
                provider_id: "amazon-bedrock".to_string(),
                model_id: "auto".to_string(),
                message_count: 7,
                total_tokens: 18,
                reason: INCOMPLETE_MODEL_PRICING_REASON,
            }
        );
    }

    #[test]
    fn submission_zeroes_unpriced_concrete_models() {
        let concrete = UnifiedMessage::new(
            "synthetic",
            "gemini-3.5-pro",
            "google",
            "concrete",
            1_736_510_400_000,
            TokenBreakdown {
                input: 1,
                ..Default::default()
            },
            0.0,
        );
        // Populated but not covering this model — see `unrelated_litellm_dataset`.
        let pricing = pricing::PricingService::new(unrelated_litellm_dataset(), HashMap::new());

        let graph = build_graph_from_messages(
            vec![concrete],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("one unpriced model must not block the submission");

        assert_eq!(graph.summary.total_tokens, 1);
        assert_eq!(graph.summary.total_cost, 0.0);
        assert_eq!(graph.incomplete_cost_dates.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage,
            vec![UnpricedSubmissionUsage {
                provider_id: "google".to_string(),
                model_id: "gemini-3.5-pro".to_string(),
                message_count: 1,
                total_tokens: 1,
                reason: MISSING_MODEL_PRICING_REASON,
            }]
        );
    }

    /// An unscoped model-part fallback proves only the model spelling, not
    /// which provider served it. The estimate remains available locally, while
    /// submission zeroes it with the provider-specific evidence gap.
    #[test]
    fn submission_zeroes_cross_provider_model_part_estimate() {
        let openrouter = HashMap::from([(
            "vendor/atlas-chat".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(1e-6),
                output_cost_per_token: Some(2e-6),
                ..Default::default()
            },
        )]);
        let pricing = pricing::PricingService::new(HashMap::new(), openrouter);
        let message = UnifiedMessage::new(
            "synthetic",
            "atlas-chat",
            "unknown",
            "cross-provider-model-part",
            1_736_510_400_000,
            TokenBreakdown {
                input: 100,
                output: 50,
                ..Default::default()
            },
            0.0,
        );

        let estimate = pricing
            .lookup_with_source("atlas-chat", None)
            .expect("the model-part estimate remains available for reporting");
        assert_eq!(estimate.matched_key, "vendor/atlas-chat");
        assert_eq!(
            estimate.evidence.kind,
            pricing::lookup::ResolutionKind::ModelPart
        );

        let graph = build_graph_from_messages(
            vec![message],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("the unsafe estimate must be zeroed, not abort the graph");

        assert_eq!(graph.summary.total_tokens, 150);
        assert_eq!(graph.summary.total_cost, 0.0);
        assert_eq!(graph.incomplete_cost_dates.len(), 1);
        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0].reason,
            UNVERIFIED_PROVIDER_IDENTITY_REASON
        );
    }

    /// Prefix probing and provider-tag aliases are useful lookup fallbacks,
    /// not proof that the recorded provider used the candidate's billing
    /// endpoint. Both stay estimate-only at the submission boundary.
    #[test]
    fn submission_zeroes_provider_prefix_and_cross_endpoint_alias_estimates() {
        let litellm = HashMap::from([
            (
                "anthropic/atlas-chat".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(1e-6),
                    output_cost_per_token: Some(2e-6),
                    ..Default::default()
                },
            ),
            (
                "vertex_ai/vertex-chat".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(3e-6),
                    output_cost_per_token: Some(6e-6),
                    ..Default::default()
                },
            ),
            (
                "vertex_ai/accounts/anthropic/models/vertex-chat".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(3e-6),
                    output_cost_per_token: Some(6e-6),
                    ..Default::default()
                },
            ),
        ]);
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let usage = TokenBreakdown {
            input: 100,
            output: 50,
            ..Default::default()
        };
        let messages = vec![
            UnifiedMessage::new(
                "synthetic",
                "atlas-chat",
                "synthetic",
                "provider-prefix",
                1_736_510_400_000,
                usage.clone(),
                0.0,
            ),
            UnifiedMessage::new(
                "synthetic",
                "vertex-chat",
                "anthropic",
                "cross-endpoint-alias",
                1_736_510_400_001,
                usage.clone(),
                0.0,
            ),
            UnifiedMessage::new(
                "synthetic",
                "accounts/anthropic/models/vertex-chat",
                "anthropic",
                "scoped-cross-endpoint-alias",
                1_736_510_400_002,
                usage,
                0.0,
            ),
        ];

        let graph = build_graph_from_messages(
            messages,
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("unsafe estimates must be zeroed, not abort the graph");

        assert_eq!(graph.summary.total_tokens, 450);
        assert_eq!(graph.summary.total_cost, 0.0);
        assert_eq!(graph.unpriced_submission_usage.len(), 3);
        for usage in graph.unpriced_submission_usage {
            assert_eq!(usage.reason, UNVERIFIED_PROVIDER_IDENTITY_REASON);
        }

        // Source-constrained OpenRouter uses a separate scoped wrapper. Keep a
        // graph-level guard with only that source loaded so it cannot regress
        // independently from the auto/LiteLLM path above.
        let openrouter_pricing = pricing::PricingService::new(
            HashMap::new(),
            HashMap::from([(
                "vertex_ai/accounts/anthropic/models/vertex-chat".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(3e-6),
                    output_cost_per_token: Some(6e-6),
                    ..Default::default()
                },
            )]),
        );
        let openrouter_graph = build_graph_from_messages(
            vec![UnifiedMessage::new(
                "synthetic",
                "accounts/anthropic/models/vertex-chat",
                "anthropic",
                "openrouter-scoped-cross-endpoint-alias",
                1_736_510_400_003,
                TokenBreakdown {
                    input: 100,
                    output: 50,
                    ..Default::default()
                },
                0.0,
            )],
            Some(&openrouter_pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("the OpenRouter alias estimate must be zeroed");
        assert_eq!(openrouter_graph.summary.total_tokens, 150);
        assert_eq!(openrouter_graph.summary.total_cost, 0.0);
        assert_eq!(
            openrouter_graph.unpriced_submission_usage[0].reason,
            UNVERIFIED_PROVIDER_IDENTITY_REASON
        );
    }

    /// A fuzzy lookup with one candidate is zeroed because nothing proves
    /// the priced key names the model that was used — not because candidates
    /// disagreed. There is only one candidate, so it cannot disagree with
    /// anything, and reporting a disagreement would send audit and submission
    /// diagnostics after a conflict that does not exist.
    #[test]
    fn submission_zeroes_single_candidate_fuzzy_price_for_unverified_identity() {
        let litellm = HashMap::from([(
            "vendor-a/atlas-chat-preview".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(1e-6),
                output_cost_per_token: Some(2e-6),
                ..Default::default()
            },
        )]);
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let message = UnifiedMessage::new(
            "synthetic",
            "atlas-chat",
            "unknown",
            "single-candidate",
            1_736_510_400_000,
            TokenBreakdown {
                input: 100,
                output: 50,
                ..Default::default()
            },
            0.0,
        );

        let resolution = pricing
            .lookup_with_source_and_provider("atlas-chat", None, Some("unknown"))
            .expect("the estimate still resolves for reporting");
        assert_eq!(resolution.evidence.candidate_count, 1);
        assert!(
            resolution.evidence.price_consensus,
            "a lone candidate agrees with itself"
        );
        assert!(!resolution.evidence.exact_model_identity);

        let graph = build_graph_from_messages(
            vec![message],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("an unverified estimate must be zeroed, not abort the graph");

        assert_eq!(graph.summary.total_tokens, 150);
        assert_eq!(graph.summary.total_cost, 0.0);
        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0].reason,
            UNVERIFIED_MODEL_IDENTITY_REASON
        );
    }

    #[test]
    fn submission_zeroes_ambiguous_fuzzy_price_with_specific_reason() {
        let litellm = HashMap::from([
            (
                "vendor-a/atlas-chat-preview".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(1e-6),
                    output_cost_per_token: Some(2e-6),
                    ..Default::default()
                },
            ),
            (
                "vendor-b/atlas-chat-beta".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(3e-6),
                    output_cost_per_token: Some(6e-6),
                    ..Default::default()
                },
            ),
        ]);
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let message = UnifiedMessage::new(
            "synthetic",
            "atlas-chat",
            "unknown",
            "ambiguous",
            1_736_510_400_000,
            TokenBreakdown {
                input: 100,
                output: 50,
                ..Default::default()
            },
            0.0,
        );

        let graph = build_graph_from_messages(
            vec![message],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("an ambiguous estimate must be zeroed, not abort the graph");

        assert_eq!(graph.summary.total_tokens, 150);
        assert_eq!(graph.summary.total_cost, 0.0);
        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0].reason,
            AMBIGUOUS_MODEL_PRICING_REASON
        );
    }

    /// Regression (#1211): the reporting lookup and the stricter submission
    /// filter must agree when a first-party provider row competes with nested
    /// reseller prices, and when OpenAI fast mode decorates a base GPT id.
    #[test]
    fn submission_keeps_first_party_prices_and_openai_fast_mode() {
        let pricing = pricing::PricingService::new_with_custom_and_models_dev(
            pricing::custom::CustomPricing::default(),
            HashMap::from([(
                "openai/gpt-5.5".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(5e-6),
                    output_cost_per_token: Some(30e-6),
                    ..Default::default()
                },
            )]),
            HashMap::new(),
            HashMap::from([
                (
                    "anthropic/claude-opus-4-8".to_string(),
                    pricing::ModelPricing {
                        input_cost_per_token: Some(5e-6),
                        output_cost_per_token: Some(25e-6),
                        ..Default::default()
                    },
                ),
                (
                    "gateway/anthropic/claude-opus-4-8".to_string(),
                    pricing::ModelPricing {
                        input_cost_per_token: Some(8e-6),
                        output_cost_per_token: Some(40e-6),
                        ..Default::default()
                    },
                ),
                (
                    "vercel/openai/gpt-5.5-fast".to_string(),
                    pricing::ModelPricing {
                        input_cost_per_token: Some(9e-6),
                        output_cost_per_token: Some(54e-6),
                        ..Default::default()
                    },
                ),
            ]),
        );
        let messages = vec![
            UnifiedMessage::new(
                "synthetic",
                "claude-opus-4-8",
                "anthropic",
                "first-party-provider-row",
                1_736_510_400_000,
                TokenBreakdown {
                    input: 100,
                    output: 50,
                    ..Default::default()
                },
                0.0,
            ),
            UnifiedMessage::new(
                "synthetic",
                "gpt-5.5-fast",
                "openai",
                "openai-fast-mode",
                1_736_510_400_001,
                TokenBreakdown {
                    input: 100,
                    output: 50,
                    ..Default::default()
                },
                0.0,
            ),
        ];

        let (submitted, zeroed, unpriced_usage, incomplete_dates) =
            prepare_submission_pricing(messages, Some(&pricing));

        assert_eq!(submitted.len(), 2);
        assert!(zeroed.is_empty());
        assert!(unpriced_usage.is_empty());
        assert!(incomplete_dates.is_empty());
    }

    #[test]
    fn submission_reports_ambiguous_evidence_from_a_borrowed_bucket_rate() {
        let disputed_cache_row = |cache_read: f64| pricing::ModelPricing {
            input_cost_per_token: Some(1e-6),
            output_cost_per_token: Some(2e-6),
            cache_read_input_token_cost: Some(cache_read),
            ..Default::default()
        };
        let litellm = HashMap::from([
            (
                "azure_ai/atlas-chat".to_string(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(1e-6),
                    output_cost_per_token: Some(2e-6),
                    ..Default::default()
                },
            ),
            (
                "vendor-a/atlas-chat-preview".to_string(),
                disputed_cache_row(5e-7),
            ),
            (
                "vendor-b/atlas-chat-beta".to_string(),
                disputed_cache_row(9e-7),
            ),
        ]);
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let message = UnifiedMessage::new(
            "synthetic",
            "atlas-chat",
            "azure",
            "borrowed-ambiguous-cache-rate",
            1_736_510_400_000,
            TokenBreakdown {
                input: 100,
                output: 50,
                cache_read: 20,
                ..Default::default()
            },
            0.0,
        );

        let resolution = pricing
            .resolve_for_usage_with_provider(
                &message.model_id,
                Some(&message.provider_id),
                &message.tokens,
            )
            .expect("the estimate should remain visible");
        assert_eq!(
            resolution.evidence.submission_safety_gap(),
            Some(pricing::lookup::SubmissionSafetyGap::PriceDisagreement)
        );

        let graph = build_graph_from_messages(
            vec![message],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("ambiguous borrowed pricing must be zeroed, not abort the graph");

        assert_eq!(graph.summary.total_tokens, 170);
        assert_eq!(graph.summary.total_cost, 0.0);
        assert_eq!(graph.unpriced_submission_usage.len(), 1);
        assert_eq!(
            graph.unpriced_submission_usage[0].reason,
            AMBIGUOUS_MODEL_PRICING_REASON
        );
    }

    #[test]
    fn submission_zeroes_usage_with_an_unpriced_cache_write_bucket() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gpt-5.5".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(5e-6),
                output_cost_per_token: Some(30e-6),
                cache_read_input_token_cost: Some(0.5e-6),
                ..Default::default()
            },
        );
        litellm.insert(
            "gpt-4o".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(1e-6),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let incomplete = UnifiedMessage::new(
            "hermes",
            "gpt-5.5",
            "custom",
            "incomplete",
            1_736_510_400_000,
            TokenBreakdown {
                input: 10,
                cache_read: 20,
                cache_write: 30,
                ..Default::default()
            },
            0.0,
        );
        let covered = UnifiedMessage::new(
            "synthetic",
            "gpt-4o",
            "openai",
            "covered",
            1_736_510_400_000,
            TokenBreakdown {
                input: 40,
                ..Default::default()
            },
            0.0,
        );

        let graph = build_graph_from_messages(
            vec![incomplete, covered],
            Some(&pricing),
            GraphPricingRequirement::Submission,
            std::time::Instant::now(),
            &crate::bucket_tz::BucketTimezone::Local,
        )
        .expect("an incomplete cache rate must not block covered usage");

        assert_eq!(graph.summary.total_tokens, 100);
        assert_eq!(graph.incomplete_cost_dates.len(), 1);
        let incomplete_client = graph.contributions[0]
            .clients
            .iter()
            .find(|client| client.model_id == "gpt-5.5")
            .expect("the unpriced model's tokens must stay in the payload");
        assert_eq!(incomplete_client.tokens.total(), 60);
        assert_eq!(incomplete_client.cost, 0.0);
        assert_eq!(
            graph.unpriced_submission_usage,
            vec![UnpricedSubmissionUsage {
                provider_id: "custom".to_string(),
                model_id: "gpt-5.5".to_string(),
                message_count: 1,
                total_tokens: 60,
                reason: INCOMPLETE_MODEL_PRICING_REASON,
            }]
        );
    }

    #[test]
    fn strict_pricing_validation_accepts_bundled_pricing() {
        let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());
        let message = UnifiedMessage::new(
            "cursor",
            "composer-2.5",
            "cursor",
            "bundled",
            1_733_011_200_000,
            TokenBreakdown {
                input: 1,
                ..Default::default()
            },
            0.0,
        );

        assert!(validate_priced_messages(&[message], Some(&pricing)).is_ok());
    }

    #[test]
    fn strict_pricing_validation_ignores_filtered_out_unpriced_usage() {
        let mut old = UnifiedMessage::new(
            "synthetic",
            "unlisted-model",
            "provider",
            "old",
            1_733_011_200_000,
            TokenBreakdown {
                input: 1,
                ..Default::default()
            },
            0.0,
        );
        old.date = "2020-01-01".to_string();
        let options = ReportOptions {
            since: Some("2021-01-01".to_string()),
            ..Default::default()
        };
        let filtered: Vec<_> = vec![old]
            .into_iter()
            .filter(|message| message_passes_report_filter(message, &options))
            .collect();

        assert!(validate_priced_messages(
            &filtered,
            Some(&pricing::PricingService::new(
                HashMap::new(),
                HashMap::new()
            ))
        )
        .is_ok());
    }

    #[test]
    fn strict_pricing_validation_requires_each_populated_bucket_to_have_a_base_rate() {
        let mut custom = HashMap::new();
        custom.insert(
            "input-only".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.0),
                ..Default::default()
            },
        );
        custom.insert(
            "output-only".to_string(),
            pricing::ModelPricing {
                output_cost_per_token: Some(1e-6),
                ..Default::default()
            },
        );
        custom.insert(
            "tier-only".to_string(),
            pricing::ModelPricing {
                input_cost_per_token_above_272k_tokens: Some(1e-6),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new_with_custom(
            pricing::custom::CustomPricing::from_models(custom),
            HashMap::new(),
            HashMap::new(),
        );
        let usage = |model, input, output, reasoning, cache_read, cache_write| {
            UnifiedMessage::new(
                "synthetic",
                model,
                "provider",
                model,
                1_733_011_200_000,
                TokenBreakdown {
                    input,
                    output,
                    reasoning,
                    cache_read,
                    cache_write,
                },
                0.0,
            )
        };

        assert!(
            validate_priced_messages(&[usage("input-only", 1, 0, 0, 0, 0)], Some(&pricing)).is_ok()
        );
        assert!(
            validate_priced_messages(&[usage("input-only", 0, 1, 0, 0, 0)], Some(&pricing))
                .is_err()
        );
        assert!(
            validate_priced_messages(&[usage("output-only", 0, 1, 1, 0, 0)], Some(&pricing))
                .is_ok()
        );
        assert!(
            validate_priced_messages(&[usage("output-only", 1, 0, 0, 0, 0)], Some(&pricing))
                .is_err()
        );
        assert!(
            validate_priced_messages(&[usage("output-only", 0, 0, 0, 1, 0)], Some(&pricing))
                .is_err()
        );
        assert!(
            validate_priced_messages(&[usage("output-only", 0, 0, 0, 0, 1)], Some(&pricing))
                .is_err()
        );
        assert!(validate_priced_messages(
            &[usage("tier-only", 300_000, 0, 0, 0, 0)],
            Some(&pricing)
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn artex_scan_estimates_cost_for_priced_models_without_changing_token_counts() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"{"database":{"host":"127.0.0.1","port":5432,"user":"artex","dbname":"artex"}}"#,
        )
        .unwrap();
        let psql_dir = home.path().join("pgsql/bin");
        std::fs::create_dir_all(&psql_dir).unwrap();
        let psql = psql_dir.join("psql");
        std::fs::write(
            &psql,
            r#"#!/bin/sh
cat <<'USAGE'
{"id":1,"timestamp":1796578200000,"model":"deepseek-v4.1-flash","task_key":null,"input_tokens":100,"output_tokens":20,"cache_read":60,"cache_write":0}
{"id":2,"timestamp":1796578200001,"model":"unpriced-artex-fixture","task_key":null,"input_tokens":100,"output_tokens":20,"cache_read":60,"cache_write":0}
USAGE
"#,
        )
        .unwrap();
        std::fs::set_permissions(psql, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut env = paths::test_env::EnvGuard::capture(&["TOKENS_ARTEX_CONFIG"]);
        env.set("TOKENS_ARTEX_CONFIG", config_path);

        let pricing = pricing::PricingService::new(
            HashMap::from([(
                "deepseek/deepseek-v4.1-flash".into(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(0.0001),
                    output_cost_per_token: Some(0.0002),
                    cache_read_input_token_cost: Some(0.00002),
                    ..Default::default()
                },
            )]),
            HashMap::new(),
        );
        let messages = parse_all_messages_with_pricing_with_cache_policy(
            home.path().to_str().unwrap(),
            &["artex".to_string()],
            Some(&pricing),
            true,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::InMemory,
        );

        let [priced, unpriced] = messages.as_slice() else {
            panic!("expected the priced and unpriced ledger rows");
        };
        assert_eq!(priced.tokens.total(), 120);
        assert_eq!(priced.tokens.cache_read, 60);
        assert_eq!(priced.cost_source, sessions::CostSource::Estimated);
        assert!((priced.cost - 0.0092).abs() < 1e-12);
        assert_eq!(unpriced.tokens.total(), 120);
        assert_eq!(unpriced.cost_source, sessions::CostSource::Unknown);
        assert_eq!(unpriced.cost, 0.0);
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn new_api_scan_estimates_cost_for_priced_models_without_changing_token_counts() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"{"user_id":7,"database":{"host":"127.0.0.1","port":5432,"user":"newapi","dbname":"newapi"}}"#,
        )
        .unwrap();
        let psql_dir = home.path().join("pgsql/bin");
        std::fs::create_dir_all(&psql_dir).unwrap();
        let psql = psql_dir.join("psql");
        std::fs::write(
            &psql,
            r#"#!/bin/sh
cat <<'USAGE'
{"id":1,"user_id":7,"created_at":1796578200,"model_name":"deepseek-v4.1-flash","prompt_tokens":100,"completion_tokens":20,"token_name":null,"other":"{\"cache_tokens\":60}"}
{"id":2,"user_id":7,"created_at":1796578200,"model_name":"unpriced-new-api-fixture","prompt_tokens":100,"completion_tokens":20,"token_name":null,"other":"{\"cache_tokens\":60}"}
USAGE
"#,
        )
        .unwrap();
        std::fs::set_permissions(psql, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut env = paths::test_env::EnvGuard::capture(&["TOKENS_NEW_API_CONFIG"]);
        env.set("TOKENS_NEW_API_CONFIG", config_path);

        let pricing = pricing::PricingService::new(
            HashMap::from([(
                "deepseek/deepseek-v4.1-flash".into(),
                pricing::ModelPricing {
                    input_cost_per_token: Some(0.0001),
                    output_cost_per_token: Some(0.0002),
                    cache_read_input_token_cost: Some(0.00002),
                    ..Default::default()
                },
            )]),
            HashMap::new(),
        );
        let messages = parse_all_messages_with_pricing_with_cache_policy(
            home.path().to_str().unwrap(),
            &["new-api".to_string()],
            Some(&pricing),
            true,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::InMemory,
        );

        let [priced, unpriced] = messages.as_slice() else {
            panic!("expected the priced and unpriced ledger rows");
        };
        assert_eq!(priced.client, "new-api");
        assert_eq!(priced.tokens.input, 40);
        assert_eq!(priced.tokens.cache_read, 60);
        assert_eq!(priced.tokens.total(), 120);
        assert_eq!(priced.cost_source, sessions::CostSource::Estimated);
        assert!((priced.cost - 0.0092).abs() < 1e-12);
        assert_eq!(unpriced.tokens.total(), 120);
        assert_eq!(unpriced.cost_source, sessions::CostSource::Unknown);
        assert_eq!(unpriced.cost, 0.0);
    }

    #[test]
    fn test_apply_pricing_if_available_overrides_cost_when_pricing_exists() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gpt-4o".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "codex",
            "gpt-4o",
            "provider",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.02);
    }

    #[test]
    fn test_apply_pricing_if_available_preserves_cursor_provider_reported_cost() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gpt-4o".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "cursor",
            "gpt-4o",
            "openai",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.42,
        );
        msg.mark_provider_reported_cost();

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.42);
    }

    #[test]
    fn test_apply_pricing_if_available_applies_zed_hosted_markup() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "claude-sonnet-4-5".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "zed",
            "claude-sonnet-4-5",
            crate::sessions::zed::ZED_HOSTED_PROVIDER,
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert!((msg.cost - 0.022).abs() < 1e-12);
    }

    #[test]
    fn test_apply_pricing_if_available_skips_zed_markup_for_non_zed_client() {
        // Non-zed client with provider_id "zed.dev" must not receive the +10%
        // markup. The multiplier is gated on (client == "zed" AND provider).
        let mut litellm = HashMap::new();
        litellm.insert(
            "claude-sonnet-4-5".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "claudecode",
            "claude-sonnet-4-5",
            crate::sessions::zed::ZED_HOSTED_PROVIDER,
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        // 10 * 0.001 + 5 * 0.002 = 0.020, no markup.
        assert!((msg.cost - 0.020).abs() < 1e-12);
    }

    #[test]
    fn test_apply_pricing_if_available_skips_zed_markup_for_byok_provider() {
        // A Zed message whose provider_id is the upstream provider directly
        // (BYOK / non-hosted path) must not be marked up — the user is paying
        // the upstream API directly, not through Zed.
        let mut litellm = HashMap::new();
        litellm.insert(
            "claude-sonnet-4-5".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "zed",
            "claude-sonnet-4-5",
            "anthropic",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert!((msg.cost - 0.020).abs() < 1e-12);
    }

    #[test]
    fn test_apply_pricing_if_available_uses_reasoning_for_gemini() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gemini-2.5-pro".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "gemini",
            "gemini-2.5-pro",
            "google",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 7,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.034);
    }

    #[test]
    fn test_apply_pricing_if_available_uses_cache_read_pricing_for_gemini() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gemini-2.5-pro".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                cache_read_input_token_cost: Some(0.0001),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "gemini",
            "gemini-2.5-pro",
            "google",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 7,
                cache_write: 0,
                reasoning: 3,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.0267);
    }

    #[test]
    fn test_apply_pricing_if_available_uses_market_rate_for_free_variant() {
        let mut openrouter = HashMap::new();
        openrouter.insert(
            "z-ai/glm-4.7".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(HashMap::new(), openrouter);

        let mut msg = UnifiedMessage::new(
            "opencode",
            "glm-4.7-free",
            "modal",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.02);
    }

    #[test]
    fn test_apply_pricing_if_available_prefers_provider_aware_match() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "xai/grok-code-fast-1-0825".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        litellm.insert(
            "azure_ai/grok-code-fast-1".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.01),
                output_cost_per_token: Some(0.02),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "opencode",
            "grok-code",
            "azure",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.2);
    }

    #[test]
    fn test_apply_pricing_if_available_uses_nested_reseller_exact_match() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gpt-4".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                ..Default::default()
            },
        );
        litellm.insert(
            "azure/openai/gpt-4".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.01),
                output_cost_per_token: Some(0.02),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "opencode",
            "gpt-4",
            "azure",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.2);
    }

    #[test]
    fn test_apply_pricing_if_available_keeps_scoped_fireworks_cost_without_exact_pricing() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "fireworks_ai/accounts/fireworks/models/deepseek-r1-0528-distill-qwen3-8b".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.0000002),
                output_cost_per_token: Some(0.0000002),
                ..Default::default()
            },
        );

        let mut openrouter = HashMap::new();
        openrouter.insert(
            "deepseek/deepseek-v4-pro".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.000001),
                output_cost_per_token: Some(0.000002),
                ..Default::default()
            },
        );

        let pricing = pricing::PricingService::new(litellm, openrouter);
        let mut msg = UnifiedMessage::new(
            "opencode",
            "accounts/fireworks/models/deepseek-v4-pro",
            "fireworks",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.123,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.123);
    }

    #[test]
    fn test_apply_pricing_if_available_prefers_provider_specific_exact_match_over_plain_exact() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "gemini-2.5-pro".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                cache_creation_input_token_cost: None,
                ..Default::default()
            },
        );

        let mut openrouter = HashMap::new();
        openrouter.insert(
            "google/gemini-2.5-pro".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                output_cost_per_token: Some(0.002),
                cache_creation_input_token_cost: Some(0.01),
                ..Default::default()
            },
        );

        let pricing = pricing::PricingService::new(litellm, openrouter);

        let mut msg = UnifiedMessage::new(
            "opencode",
            "gemini-2.5-pro",
            "google",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 3,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.05);
    }

    #[test]
    fn test_apply_pricing_if_available_normalizes_openai_codex_provider() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "openai/gpt-5.2-preview".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.01),
                output_cost_per_token: Some(0.02),
                ..Default::default()
            },
        );
        litellm.insert(
            "google/gpt-5.2-preview-max".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.1),
                output_cost_per_token: Some(0.2),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "openclaw",
            "gpt-5.2",
            "openai-codex",
            "session-1",
            1_733_011_200_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.2);
    }

    #[test]
    fn test_apply_pricing_if_available_prices_claude_code_gpt_5_3_codex() {
        let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());

        let mut msg = UnifiedMessage::new(
            "claude",
            "gpt-5.3-codex",
            "openai",
            "session-1",
            1_776_000_000_000,
            TokenBreakdown {
                input: 1_000_000,
                output: 100_000,
                cache_read: 50_000,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        let expected = 1.75 + 1.4 + 0.00875;
        assert!((msg.cost - expected).abs() < 1e-12);
    }

    #[test]
    fn test_apply_pricing_if_available_prices_minimax_m3_bare_id_via_alias() {
        // #935: routers report MiniMax M3 as the bare lowercase id `minimax-m3`,
        // which is not a key in any dataset. When the session record carries no
        // usable provider hint — parsers emit `unknown` for an absent provider
        // and `normalize_provider_hint` drops it — nothing pins the lookup to
        // MiniMax's catalog, so the bare id falls through to model-part/fuzzy
        // matching over every row whose model part is `minimax-m3`.
        //
        // models.dev publishes that model part under dozens of third parties,
        // several of them at 0.0/0.0 (`kenari/minimax-m3` and
        // `nvidia/minimaxai/minimax-m3` both do today). Electing one of those
        // prices real usage at exactly $0 — which is what "pricing missing"
        // in #935 looks like from the user's side, since a row of explicit
        // zeros still counts as "priced" downstream. The alias must pin the
        // canonical first-party `minimax/MiniMax-M3` key instead.
        let mut litellm = HashMap::new();
        // Real first-party rates: $0.60 input / $2.40 output / $0.12 cache read
        // per million tokens. The cache-read rate is part of the published
        // first-party row, so the fixture carries it too — otherwise the guard
        // below would pass while cached input silently priced at $0.
        litellm.insert(
            "minimax/MiniMax-M3".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(6e-7),
                output_cost_per_token: Some(2.4e-6),
                cache_read_input_token_cost: Some(1.2e-7),
                ..Default::default()
            },
        );
        // The hosted reseller row that ships alongside it, at a deliberately
        // far-apart rate so electing it could not be mistaken for the
        // first-party result.
        litellm.insert(
            "fireworks_ai/minimax-m3".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(3e-5),
                output_cost_per_token: Some(1.2e-4),
                ..Default::default()
            },
        );
        // The zero-cost third-party row that the bare id actually elects
        // without the alias.
        let mut models_dev = HashMap::new();
        models_dev.insert(
            "kenari/minimax-m3".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.0),
                output_cost_per_token: Some(0.0),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new_with_custom_and_models_dev(
            Default::default(),
            litellm,
            HashMap::new(),
            models_dev,
        );

        // Fixture guards: both competing rows must really be in the dataset and
        // resolvable, or this test would pass for the wrong reason.
        let competing_zero = pricing
            .lookup_with_source_and_provider("kenari/minimax-m3", None, None)
            .expect("competing zero-cost models.dev row must be present");
        assert_eq!(competing_zero.matched_key, "kenari/minimax-m3");
        assert_eq!(competing_zero.pricing.input_cost_per_token, Some(0.0));
        let competing_hosted = pricing
            .lookup_with_source_and_provider("minimax-m3", None, Some("fireworks_ai"))
            .expect("competing fireworks_ai row must resolve under its own hint");
        assert_eq!(competing_hosted.matched_key, "fireworks_ai/minimax-m3");

        // The behavior the alias exists to guarantee: the bare id resolves to
        // the canonical first-party key, not to either competitor.
        let resolved = pricing
            .lookup_with_source_and_provider("minimax-m3", None, Some("unknown"))
            .expect("bare `minimax-m3` must resolve");
        assert_eq!(resolved.matched_key, "minimax/MiniMax-M3");
        assert_eq!(resolved.source, "LiteLLM");

        let mut msg = UnifiedMessage::new(
            "ollama",
            "minimax-m3",
            "unknown",
            "session-1",
            1_776_000_000_000,
            TokenBreakdown {
                input: 1_000_000,
                output: 100_000,
                cache_read: 500_000,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        // First-party: 1_000_000 * 6e-7 + 100_000 * 2.4e-6 + 500_000 * 1.2e-7
        // = 0.9. The zero-cost row would give 0.0; the fireworks row, which
        // publishes no cache-read rate, would give 42.0.
        let expected = 1_000_000.0 * 6e-7 + 100_000.0 * 2.4e-6 + 500_000.0 * 1.2e-7;
        assert!(
            (msg.cost - expected).abs() < 1e-12,
            "expected first-party minimax/MiniMax-M3 cost {expected}, got {}",
            msg.cost
        );
    }

    #[test]
    fn test_apply_pricing_if_available_prices_claude_code_minimax_model() {
        let mut litellm = HashMap::new();
        litellm.insert(
            "minimax/minimax-m2.1".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.01),
                output_cost_per_token: Some(0.02),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());

        let mut msg = UnifiedMessage::new(
            "claude",
            "MiniMax-M2.1",
            "minimax",
            "session-1",
            1_776_000_000_000,
            TokenBreakdown {
                input: 10,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        assert_eq!(msg.cost, 0.2);
    }

    #[test]
    fn test_apply_pricing_if_available_prices_kimi_k2p6_alias() {
        let mut openrouter = HashMap::new();
        openrouter.insert(
            "moonshotai/kimi-k2.6".into(),
            pricing::ModelPricing {
                input_cost_per_token: Some(9.5e-7),
                output_cost_per_token: Some(0.000004),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(HashMap::new(), openrouter);

        let mut msg = UnifiedMessage::new(
            "kimi",
            "k2p6",
            "kimi-for-coding",
            "session-1",
            1_776_000_000_000,
            TokenBreakdown {
                input: 1_000_000,
                output: 250_000,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.0,
        );

        apply_pricing_if_available(&mut msg, Some(&pricing));

        let expected = 1_000_000.0 * 9.5e-7 + 250_000.0 * 0.000004;
        assert!((msg.cost - expected).abs() < 1e-12);
        assert!(msg.cost > 0.0);
    }

    #[test]
    fn test_dedupe_latest_trae_messages_keeps_latest_timestamp_for_session() {
        let messages = vec![
            make_trae_message(
                "session-stable",
                1_700_000_002_000,
                Some("trae:session-stable:1_700_000_002"),
                0.2,
            ),
            make_trae_message(
                "session-stable",
                1_700_000_003_000,
                Some("trae:session-stable:1_700_000_003"),
                0.3,
            ),
            make_trae_message(
                "session-other",
                1_700_000_001_000,
                Some("trae:session-other:1_700_000_001"),
                0.1,
            ),
        ];

        let deduped = dedupe_latest_trae_messages(messages);

        assert_eq!(deduped.len(), 2);
        let stable = deduped
            .iter()
            .find(|msg| msg.session_id == "session-stable")
            .expect("session-stable should remain after dedupe");
        assert_eq!(stable.timestamp, 1_700_000_003_000);
        assert_eq!(stable.cost, 0.3);
        assert_eq!(
            stable.dedup_key.as_deref(),
            Some("trae:session-stable:1_700_000_003")
        );
    }

    #[test]
    fn test_dedupe_latest_trae_messages_tiebreaks_by_dedup_key() {
        let messages = vec![
            make_trae_message(
                "session-stable",
                1_700_000_010_000,
                Some("dedupe-key-a"),
                0.2,
            ),
            make_trae_message(
                "session-stable",
                1_700_000_010_000,
                Some("dedupe-key-z"),
                0.4,
            ),
            make_trae_message(
                "session-stable",
                1_700_000_009_000,
                Some("dedupe-key-m"),
                0.1,
            ),
        ];

        let deduped = dedupe_latest_trae_messages(messages);

        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].timestamp, 1_700_000_010_000);
        assert_eq!(deduped[0].dedup_key.as_deref(), Some("dedupe-key-z"));
        assert_eq!(deduped[0].cost, 0.4);
    }

    #[test]
    fn test_parse_all_messages_with_pricing_keeps_gateway_message_under_synthetic_filter() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let message_dir = temp_dir
            .path()
            .join(".local/share/opencode/storage/message/project-1");
        std::fs::create_dir_all(&message_dir).unwrap();
        std::fs::write(
            message_dir.join("msg_001.json"),
            r#"{"id":"msg-1","sessionID":"session-1","role":"assistant","modelID":"hf:deepseek-ai/DeepSeek-V3-0324","providerID":"unknown","cost":0,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1733011200000}}"#,
        )
        .unwrap();

        let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());
        let messages = parse_all_messages_with_pricing_with_cache_policy(
            temp_dir.path().to_str().unwrap(),
            &["synthetic".to_string()],
            Some(&pricing),
            false,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::InMemory,
        );

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "opencode");
        assert_eq!(messages[0].model_id, "deepseek-v3-0324");
        assert_eq!(messages[0].provider_id, "synthetic");
    }

    /// VS Code's Agent mode "Copilot" harness runs the Copilot SDK in the Agent
    /// Host, which journals sessions under `~/.copilot/session-state` rather
    /// than `workspaceStorage/*/chatSessions` (#131). A session the desktop
    /// app's `data.db` already reports must not be counted again from its
    /// journal.
    #[test]
    fn test_copilot_session_state_journals_are_parsed_once_per_session() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let copilot_home = temp_dir.path().join(".copilot");
        let checkpoint = |session: &str| {
            format!(
                "{}\n{}\n",
                format_args!(
                    r#"{{"type":"session.start","data":{{"sessionId":"{session}","version":1,"producer":"copilot-agent","copilotVersion":"1.0.111-0","startTime":"2026-11-18T10:00:00.000Z","context":{{"cwd":"/Users/alice/project"}}}},"id":"{session}-start","timestamp":"2026-11-18T10:00:00.000Z","parentId":null}}"#
                ),
                format_args!(
                    r#"{{"type":"session.usage_checkpoint","data":{{"totalNanoAiu":0,"providerModelMetrics":[{{"modelId":"gpt-5.4","provider":{{"id":"github-copilot","kind":"copilot","label":"GitHub Copilot"}},"metrics":{{"requests":{{"count":2,"cost":1}},"usage":{{"inputTokens":1000,"outputTokens":100,"cacheReadTokens":400,"cacheWriteTokens":0,"reasoningTokens":0}}}}}}]}},"id":"{session}-checkpoint","timestamp":"2026-11-18T10:05:00.000Z","parentId":"{session}-start"}}"#
                ),
            )
        };
        for session in ["agent-host-session", "desktop-session"] {
            let dir = copilot_home.join("session-state").join(session);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("events.jsonl"), checkpoint(session)).unwrap();
        }
        let conn = rusqlite::Connection::open(copilot_home.join("data.db")).unwrap();
        conn.execute_batch(
            r#"CREATE TABLE sessions (id TEXT, title TEXT, model TEXT, total_input_tokens INTEGER,
                total_output_tokens INTEGER, total_cached_tokens INTEGER, total_reasoning_tokens INTEGER,
                total_nano_aiu INTEGER, created_at TEXT);
            INSERT INTO sessions VALUES ('desktop-session', 't', 'gpt-5.4', 1000, 100, 400, 0, 0, '2026-11-18T10:00:00Z');"#,
        )
        .unwrap();
        drop(conn);

        let count_by_session = |messages: &[(String, i64)]| {
            let mut counts: HashMap<String, i64> = HashMap::new();
            for (session, output) in messages {
                *counts.entry(session.clone()).or_default() += output;
            }
            counts
        };

        let streamed = parse_all_messages_with_pricing_with_cache_policy(
            temp_dir.path().to_str().unwrap(),
            &["copilot".to_string()],
            None,
            false,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::InMemory,
        );
        let streamed: Vec<(String, i64)> = streamed
            .iter()
            .map(|m| (m.session_id.clone(), m.tokens.output))
            .collect();
        let streamed = count_by_session(&streamed);
        assert_eq!(streamed.get("agent-host-session"), Some(&100));
        assert_eq!(streamed.get("desktop-session"), Some(&100));
    }

    #[test]
    fn test_parse_all_messages_fireworks_provider_kept_under_synthetic_only_filter() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let message_dir = temp_dir
            .path()
            .join(".local/share/opencode/storage/message/project-1");
        std::fs::create_dir_all(&message_dir).unwrap();
        std::fs::write(
            message_dir.join("msg_001.json"),
            r#"{"id":"msg-1","sessionID":"session-1","role":"assistant","modelID":"accounts/fireworks/models/deepseek-v3-0324","providerID":"fireworks","cost":0.1,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1733011200000}}"#,
        )
        .unwrap();

        let pricing = pricing::PricingService::new(HashMap::new(), HashMap::new());
        let messages = parse_all_messages_with_pricing_with_cache_policy(
            temp_dir.path().to_str().unwrap(),
            &["synthetic".to_string()],
            Some(&pricing),
            false,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::InMemory,
        );

        assert_eq!(
            messages.len(),
            1,
            "fireworks gateway message must not be dropped when filtering for synthetic"
        );
        assert_eq!(messages[0].client, "opencode");
        assert_eq!(messages[0].model_id, "deepseek-v3-0324");
        // Provider is canonicalized by the opencode parser (fireworks -> fireworks_ai).
        assert_eq!(messages[0].provider_id, "fireworks_ai");
    }

    #[test]
    fn test_opencode_embedded_cost_survives_repricing_while_missing_cost_reprices() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let message_dir = temp_dir
            .path()
            .join(".local/share/opencode/storage/message/project-1");
        std::fs::create_dir_all(&message_dir).unwrap();
        std::fs::write(
            message_dir.join("msg_reported.json"),
            r#"{"id":"msg-reported","sessionID":"session-1","role":"assistant","modelID":"gpt-4o","providerID":"openai","cost":0.05,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1733011200000}}"#,
        )
        .unwrap();
        std::fs::write(
            message_dir.join("msg_missing.json"),
            r#"{"id":"msg-missing","sessionID":"session-1","role":"assistant","modelID":"gpt-4o","providerID":"openai","tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1733011201000}}"#,
        )
        .unwrap();

        let mut litellm = HashMap::new();
        litellm.insert(
            "openai/gpt-4o".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.01),
                output_cost_per_token: Some(0.02),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let messages = parse_all_messages_with_pricing_with_cache_policy(
            temp_dir.path().to_str().unwrap(),
            &["opencode".to_string()],
            Some(&pricing),
            false,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::InMemory,
        );

        let embedded = messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("msg-reported"))
            .expect("embedded-cost message should parse");
        let missing = messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("msg-missing"))
            .expect("missing-cost message should parse");
        assert_eq!(
            embedded.cost, 0.05,
            "OpenCode computes cost at request time; the embedded value must not be overwritten by LiteLLM repricing"
        );
        assert_eq!(embedded.cost_source, crate::CostSource::ProviderReported);
        assert_eq!(missing.cost, 0.2);
        assert_eq!(missing.cost_source, crate::CostSource::Estimated);
    }

    #[test]
    fn test_gjc_explicit_zero_cost_is_preserved_while_absent_cost_reprices() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let session_dir = temp_dir.path().join(".gjc/agent/sessions/project-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("session.jsonl"),
            r#"{"type":"session","id":"gjc_ses_cost","cwd":"/work/project-1"}
{"type":"message","id":"msg_zero","message":{"role":"assistant","model":"gpt-4o","provider":"openai","timestamp":1733011200000,"usage":{"input":10,"output":5,"cost":{"total":0.0}}}}
{"type":"message","id":"msg_absent","message":{"role":"assistant","model":"gpt-4o","provider":"openai","timestamp":1733011201000,"usage":{"input":10,"output":5}}}"#,
        )
        .unwrap();

        let mut litellm = HashMap::new();
        litellm.insert(
            "openai/gpt-4o".to_string(),
            pricing::ModelPricing {
                input_cost_per_token: Some(0.01),
                output_cost_per_token: Some(0.02),
                ..Default::default()
            },
        );
        let pricing = pricing::PricingService::new(litellm, HashMap::new());
        let messages = parse_all_messages_with_pricing_with_cache_policy(
            temp_dir.path().to_str().unwrap(),
            &["gjc".to_string()],
            Some(&pricing),
            false,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::InMemory,
        );

        let explicit_zero = messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("gjc_ses_cost:msg_zero"))
            .expect("explicit-zero message should parse");
        let absent = messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("gjc_ses_cost:msg_absent"))
            .expect("absent-cost message should parse");
        assert_eq!(explicit_zero.cost, 0.0);
        assert_eq!(absent.cost, 0.2);
    }

    #[test]
    fn test_gjc_idless_replay_dedup_stable_across_ordinal_shift() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let session_dir = temp_dir.path().join(".gjc/agent/sessions/project-1");
        let child_dir = session_dir.join("session");
        std::fs::create_dir_all(&child_dir).unwrap();
        let assistant_line = r#"{"type":"message","message":{"role":"assistant","model":"gpt-4o","provider":"openai","timestamp":1733011200000,"usage":{"input":10,"output":5,"cost":{"total":0.03}}}}"#;
        std::fs::write(
            session_dir.join("session.jsonl"),
            format!(
                "{}\n{}\n",
                r#"{"type":"session","id":"gjc_ses_replay_idless","cwd":"/work/project-1"}"#,
                assistant_line
            ),
        )
        .unwrap();
        std::fs::write(
            child_dir.join("1-replay.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                r#"{"type":"session","id":"gjc_ses_replay_idless","cwd":"/work/project-1"}"#,
                r#"{"type":"service_tier_change","tier":"pro"}"#,
                assistant_line
            ),
        )
        .unwrap();

        let messages = parse_all_messages_with_pricing_with_cache_policy(
            temp_dir.path().to_str().unwrap(),
            &["gjc".to_string()],
            None,
            false,
            &scanner::ScannerSettings::default(),
            SourceCachePolicy::InMemory,
        );

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].cost, 0.03);
    }

    fn devin_duplicate_request_db(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY,
                 working_directory TEXT NOT NULL,
                 backend_type TEXT NOT NULL,
                 model TEXT NOT NULL,
                 title TEXT,
                 agent_mode TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 last_activity_at INTEGER NOT NULL
             );
             CREATE TABLE message_nodes (
                 row_id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL,
                 node_id INTEGER NOT NULL,
                 parent_node_id INTEGER,
                 chat_message TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 metadata TEXT
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, working_directory, backend_type, model, agent_mode, created_at, last_activity_at) VALUES ('dup-session', '/tmp/project', 'windsurf', 'gpt-5', 'accept-edits', 1, 1)",
            [],
        )
        .unwrap();
        // req-a is persisted in three rows, req-b in two: five rows, two
        // API responses (missuo/tokens#109).
        for (node_id, request_id, input, output) in [
            (1, "req-a", 100, 10),
            (2, "req-a", 100, 10),
            (3, "req-b", 200, 20),
            (4, "req-a", 100, 10),
            (5, "req-b", 200, 20),
        ] {
            let chat = format!(
                r#"{{"role":"assistant","metadata":{{"request_id":"{request_id}","generation_model":"gpt-5","metrics":{{"input_tokens":{input},"output_tokens":{output}}}}}}}"#
            );
            conn.execute(
                "INSERT INTO message_nodes (session_id, node_id, chat_message, created_at) VALUES ('dup-session', ?1, ?2, 1700000000)",
                rusqlite::params![node_id, chat],
            )
            .unwrap();
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_devin_cli_rows_sharing_a_request_id_count_once() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let temp_dir = tempfile::TempDir::new().unwrap();
        devin_duplicate_request_db(&temp_dir.path().join(".local/share/devin/cli/sessions.db"));
        let home = temp_dir.path().to_str().unwrap().to_string();

        let unified = parse_all_messages_with_pricing(&home, &["devin-cli".to_string()], None);
        assert_eq!(unified.len(), 2);
        assert_eq!(unified.iter().map(|m| m.tokens.input).sum::<i64>(), 300);
        assert_eq!(unified.iter().map(|m| m.tokens.output).sum::<i64>(), 30);
    }

    #[test]
    fn test_devin_desktop_lookup_cache_separates_database_snapshots() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join("sessions.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY,
                 title TEXT,
                 model TEXT,
                 working_directory TEXT
             );
             INSERT INTO sessions (id, title, model, working_directory)
             VALUES ('cli-session', 'Snapshot task', 'gpt-5', '/tmp/project');",
        )
        .unwrap();
        drop(conn);

        let desktop_path = temp_dir.path().join("desktop-file.ndjson");
        std::fs::write(
            &desktop_path,
            concat!(
                r#"{"notification":{"sessionUpdate":"session_info_update","title":"Snapshot task"}}"#,
                "\n",
                r#"{"notification":{"sessionUpdate":"usage_update","_meta":{"cognition.ai/inputTokens":100,"cognition.ai/outputTokens":20}}}"#,
                "\n"
            ),
        )
        .unwrap();

        let first_fingerprint =
            match message_cache::SourceFingerprint::check_devin_desktop_path_samples_only(
                &desktop_path,
                std::slice::from_ref(&db_path),
                None,
            )
            .unwrap()
            {
                message_cache::FingerprintStatus::Changed(fingerprint) => fingerprint,
                message_cache::FingerprintStatus::Unchanged => {
                    panic!("an uncached Desktop source must build a fingerprint")
                }
            };
        let lookup_cache = std::sync::Mutex::new(HashMap::new());
        let first_cell = super::devin_desktop_lookup_cell_for_snapshot(
            &lookup_cache,
            std::slice::from_ref(&db_path),
            &first_fingerprint,
        );
        let first_lookup = first_cell.get_or_init(|| {
            crate::sessions::devin::load_devin_desktop_session_lookup(std::slice::from_ref(
                &db_path,
            ))
        });
        let first_messages = crate::sessions::devin::parse_devin_desktop_ndjson_with_lookup(
            &desktop_path,
            first_lookup,
        );
        assert_eq!(first_messages[0].model_id, "gpt-5");

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE sessions SET model = 'claude-sonnet-4' WHERE id = 'cli-session'",
            [],
        )
        .unwrap();
        drop(conn);

        let second_fingerprint =
            match message_cache::SourceFingerprint::check_devin_desktop_path_samples_only(
                &desktop_path,
                std::slice::from_ref(&db_path),
                None,
            )
            .unwrap()
            {
                message_cache::FingerprintStatus::Changed(fingerprint) => fingerprint,
                message_cache::FingerprintStatus::Unchanged => {
                    panic!("an uncached Desktop source must build a fingerprint")
                }
            };
        assert_ne!(
            first_fingerprint.related_files,
            second_fingerprint.related_files
        );

        let second_cell = super::devin_desktop_lookup_cell_for_snapshot(
            &lookup_cache,
            std::slice::from_ref(&db_path),
            &second_fingerprint,
        );
        assert!(
            !std::sync::Arc::ptr_eq(&first_cell, &second_cell),
            "different database snapshots must not share a lookup cell"
        );
        let second_lookup = second_cell.get_or_init(|| {
            crate::sessions::devin::load_devin_desktop_session_lookup(std::slice::from_ref(
                &db_path,
            ))
        });
        let second_messages = crate::sessions::devin::parse_devin_desktop_ndjson_with_lookup(
            &desktop_path,
            second_lookup,
        );
        assert_eq!(second_messages[0].model_id, "claude-sonnet-4");
        assert_eq!(lookup_cache.lock().unwrap().len(), 2);
    }

    #[test]
    fn test_submit_default_graph_includes_antigravity_cache_rows() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        // Resolved rather than hardcoded: under an explicit home the config
        // root is `~/.config/tokens` on Unix and
        // `%HOME%\AppData\Roaming\tokens` on Windows, so the Unix spelling
        // put the fixture outside the tree the scan walks and the graph came
        // back empty.
        let sessions_dir = std::path::PathBuf::from(
            ClientId::Antigravity
                .data()
                .resolve_path_with_env_strategy(&temp_dir.path().to_string_lossy(), false),
        );
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("ag-submit.jsonl"),
            r#"{"type":"usage","sessionId":"ag-submit","modelId":"model_placeholder_m84","timestamp":1711200000000,"input":12,"output":4,"cacheRead":2,"cacheWrite":0,"reasoning":1,"responseId":"resp-ag"}
"#,
        )
        .unwrap();

        let mut clients: Vec<String> = ClientId::iter()
            .filter(|client| client.submit_default())
            .map(|client| client.as_str().to_string())
            .collect();
        clients.push("synthetic".to_string());

        let rt = tokio::runtime::Runtime::new().unwrap();
        let graph = rt
            .block_on(generate_graph_with_loaded_pricing(
                ReportOptions {
                    home_dir: Some(temp_dir.path().to_string_lossy().to_string()),
                    use_env_roots: false,
                    clients: Some(clients),
                    since: None,
                    until: None,
                    year: None,
                    scanner_settings: scanner::ScannerSettings::default(),
                },
                None,
                GraphPricingRequirement::Lenient,
            ))
            .unwrap();

        assert_eq!(graph.summary.clients, vec!["antigravity"]);
        assert_eq!(graph.summary.models, vec!["gemini-3-flash-preview"]);
        assert_eq!(graph.summary.total_tokens, 19);
        assert_eq!(graph.contributions.len(), 1);
        assert_eq!(graph.contributions[0].clients[0].client, "antigravity");
        assert_eq!(
            graph.contributions[0].clients[0].model_id,
            "gemini-3-flash-preview"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_refreshes_cc_mirror_provider_when_variant_metadata_changes() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let variant_dir = source_home.path().join(".cc-mirror/kimi-code");
            let config_dir = source_home.path().join("mirror-configs/kimi-code");
            let project_dir = config_dir.join("projects/project-one");
            std::fs::create_dir_all(&project_dir).unwrap();
            std::fs::create_dir_all(&variant_dir).unwrap();
            let variant_path = variant_dir.join("variant.json");
            std::fs::write(
                &variant_path,
                format!(
                    r#"{{"name":"kimi-code","provider":"kimi","configDir":{}}}"#,
                    paths::json_path_literal(&config_dir)
                ),
            )
            .unwrap();
            let session_path = project_dir.join("session.jsonl");
            std::fs::write(
                &session_path,
                r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
"#,
            )
            .unwrap();

            let first_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
            );
            assert_eq!(first_messages.len(), 1);
            assert_eq!(first_messages[0].client, "cc-mirror/kimi-code");
            assert_eq!(first_messages[0].provider_id, "kimi");

            std::fs::write(
                &variant_path,
                format!(
                    r#"{{"name":"kimi-code","provider":"minimax","configDir":{}}}"#,
                    paths::json_path_literal(&config_dir)
                ),
            )
            .unwrap();

            let refreshed_messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
            );
            assert_eq!(refreshed_messages.len(), 1);
            assert_eq!(refreshed_messages[0].client, "cc-mirror/kimi-code");
            assert_eq!(refreshed_messages[0].provider_id, "minimax");
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_keeps_normal_claude_when_cc_mirror_points_at_claude_config() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());

        {
            let claude_dir = source_home.path().join(".claude");
            let project_dir = claude_dir.join("projects/project-one");
            std::fs::create_dir_all(&project_dir).unwrap();
            let session_path = project_dir.join("session.jsonl");
            std::fs::write(
                &session_path,
                r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
"#,
            )
            .unwrap();

            let variant_dir = source_home.path().join(".cc-mirror/plain-mirror");
            std::fs::create_dir_all(&variant_dir).unwrap();
            std::fs::write(
                variant_dir.join("variant.json"),
                format!(
                    r#"{{"name":"plain-mirror","provider":"mirror","configDir":{}}}"#,
                    paths::json_path_literal(&claude_dir)
                ),
            )
            .unwrap();

            let messages = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
            );
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].client, "claude");
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_counts_turn_copied_across_cindy_accounts_once() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let turn = r#"{"type":"assistant","timestamp":"2026-12-09T10:00:00.000Z","requestId":"req_cindy","message":{"id":"msg_cindy","model":"claude-opus-5-5","usage":{"input_tokens":100,"output_tokens":50}}}
"#;
        for account in [
            ".claude-cindy-0123456789ab-11111111-2222-4333-8444-555555555554",
            ".claude-cindy-0123456789ab-33333333-4444-4555-8666-777777777777",
        ] {
            let project_dir = source_home.path().join(account).join("projects/C--work");
            std::fs::create_dir_all(&project_dir).unwrap();
            std::fs::write(project_dir.join("session.jsonl"), turn).unwrap();
        }

        let messages = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["claude".to_string()],
            None,
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "claude");
        assert_eq!(messages[0].tokens.output, 50);
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_counts_codex_rollout_imported_into_cindy_once() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let rollout = |provider: &str| {
            let meta = format!(
                r#"{{"timestamp":"2026-12-01T08:00:00Z","type":"session_meta","payload":{{"id":"01a24335-1f97-7f11-8275-c5504d66cebc","source":"interactive","model_provider":"{provider}","cwd":"/repo"}}}}"#
            );
            [
                meta.as_str(),
                r#"{"timestamp":"2026-12-01T08:00:01Z","type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
                r#"{"timestamp":"2026-12-01T08:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30,"output_tokens":3,"total_tokens":33},"last_token_usage":{"input_tokens":30,"output_tokens":3,"total_tokens":33}}}}"#,
                "",
            ]
            .join("\n")
        };
        let name = "rollout-2026-12-01T08-00-00-01a24335-1f97-7f11-8275-c5504d66cebc.jsonl";
        let app_data = crate::clients::PathRoot::AppData
            .resolve_with_env_strategy(source_home.path().to_str().unwrap(), false);
        let cindy_home = std::path::PathBuf::from(app_data).join("CindyGlobal/codex-home");
        for (codex_home, provider) in [
            (source_home.path().join(".codex"), "openai"),
            (cindy_home.clone(), "cindy_gateway"),
        ] {
            let sessions = codex_home.join("sessions/2026/12/01");
            std::fs::create_dir_all(&sessions).unwrap();
            std::fs::write(sessions.join(name), rollout(provider)).unwrap();
        }

        // With env roots on, this is a scan started by an agent Cindy runs.
        let mut env = crate::paths::test_env::EnvGuard::capture(&[
            "HOME",
            "XDG_CONFIG_HOME",
            "CODEX_HOME",
            "TOKENS_EXTRA_DIRS",
            "TOKENS_HEADLESS_DIR",
        ]);
        env.set("HOME", source_home.path());
        env.remove("XDG_CONFIG_HOME");
        env.set("CODEX_HOME", &cindy_home);
        env.remove("TOKENS_EXTRA_DIRS");
        env.remove("TOKENS_HEADLESS_DIR");
        for use_env_roots in [false, true] {
            let messages = parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
                use_env_roots,
                &scanner::ScannerSettings::default(),
            );
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].tokens.input, 30);
            // The Codex home is queued before built-in extra roots, so the native copy wins.
            assert_eq!(
                messages[0].provider_id, "openai",
                "use_env_roots: {use_env_roots}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_parse_all_messages_keeps_codex_last_usage_rows_from_different_providers() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions = source_home.path().join(".codex/sessions/2026/12/01");
        std::fs::create_dir_all(&sessions).unwrap();
        for (thread, provider) in [("thread-openai", "openai"), ("thread-azure", "azure")] {
            let meta = format!(
                r#"{{"timestamp":"2026-12-01T08:00:00Z","type":"session_meta","payload":{{"id":"{thread}","source":"interactive","model_provider":"{provider}","cwd":"/repo"}}}}"#
            );
            let content = [
                meta.as_str(),
                r#"{"timestamp":"2026-12-01T08:00:01Z","type":"turn_context","payload":{"model":"gpt-5.5"}}"#,
                r#"{"timestamp":"2026-12-01T08:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":30,"output_tokens":3,"total_tokens":33}}}}"#,
                "",
            ]
            .join("\n");
            std::fs::write(sessions.join(format!("{thread}.jsonl")), content).unwrap();
        }

        let messages = parse_all_messages_with_pricing(
            source_home.path().to_str().unwrap(),
            &["codex".to_string()],
            None,
        );
        assert_eq!(messages.len(), 2);
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_forked_parent_and_rlm_child_are_counted_once() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions = source_home.path().join(".prime/agent/sessions");
        let child_dir = source_home
            .path()
            .join(".prime/agent/session-artifacts/z-original/sub-child");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();

        let original_path = sessions.join("z-original.jsonl");
        std::fs::write(
            sessions.join("a-fork.jsonl"),
            format!(
                r#"{{"type":"session","version":3,"id":"fork","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","parentSession":{},"rlmDepth":0}}
{{"type":"message","id":"parent","parentId":null,"timestamp":"2026-08-08T00:00:01.000Z","message":{{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-response","usage":{{"input":150,"output":70,"cacheRead":20,"cacheWrite":10,"totalTokens":250}}}}}}
{{"type":"child_usage_attributed","id":"usage-1","parentId":"parent","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{{"input":30,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":40}},"aggregateUsage":{{"input":130,"output":60,"cacheRead":20,"cacheWrite":10,"totalTokens":220}},"origin":"spawn_task"}}
{{"type":"child_usage_attributed","id":"usage-2","parentId":"usage-1","timestamp":"2026-08-08T00:00:03.000Z","targetId":"parent","childUsage":{{"input":20,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":30}},"aggregateUsage":{{"input":150,"output":70,"cacheRead":20,"cacheWrite":10,"totalTokens":250}},"origin":"spawn_task"}}
"#,
                paths::json_path_literal(&original_path)
            ),
        )
        .unwrap();
        std::fs::write(
            &original_path,
            r#"{"type":"session","version":3,"id":"original","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","parentId":null,"timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-response","usage":{"input":100,"output":50,"cacheRead":20,"cacheWrite":10,"totalTokens":180}}}
{"type":"child_usage_attributed","id":"usage-1","parentId":"parent","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{"input":30,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":40},"aggregateUsage":{"input":130,"output":60,"cacheRead":20,"cacheWrite":10,"totalTokens":220},"origin":"spawn_task"}
{"type":"child_usage_attributed","id":"usage-2","parentId":"usage-1","timestamp":"2026-08-08T00:00:03.000Z","targetId":"parent","childUsage":{"input":20,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":30},"aggregateUsage":{"input":150,"output":70,"cacheRead":20,"cacheWrite":10,"totalTokens":250},"origin":"spawn_task"}
"#,
        )
        .unwrap();
        std::fs::write(
            child_dir.join("child.jsonl"),
            format!(
                r#"{{"type":"session","version":3,"id":"child","timestamp":"2026-08-08T00:00:01.000Z","cwd":"/tmp/project","parentSession":{},"rlmDepth":1}}
{{"type":"message","id":"child-message-1","parentId":null,"timestamp":"2026-08-08T00:00:02.000Z","message":{{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"child-response-1","usage":{{"input":30,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":40}}}}}}
{{"type":"message","id":"child-message-2","parentId":"child-message-1","timestamp":"2026-08-08T00:00:03.000Z","message":{{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"child-response-2","usage":{{"input":20,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":30}}}}}}
"#,
                paths::json_path_literal(&original_path)
            ),
        )
        .unwrap();

        let clients = ["prime-agent".to_string()];
        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let cold =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        let cold_decode_calls = sessions::prime_agent::transcript_decode_call_counts();
        assert_eq!(cold_decode_calls, (3, 0));

        let warm =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            cold_decode_calls,
            "an unchanged warm scan must decode neither messages nor accounting"
        );

        for messages in [cold, warm] {
            assert_eq!(messages.len(), 3);
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                150
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.output)
                    .sum::<i64>(),
                70
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_cold_and_warm_reject_damaged_nested_attribution_usage() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = source_home.path().join(".prime/agent/sessions");
        let child_dir = source_home
            .path()
            .join(".prime/agent/session-artifacts/root/sub-child");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();
        let root_path = sessions_dir.join("root.jsonl");
        std::fs::write(
            &root_path,
            r#"{"type":"session","version":3,"id":"root","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-response","usage":{"input":100,"output":0}}}
{"type":"child_usage_attributed","id":"usage-1","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{"input":50,"out�put":999},"aggregateUsage":{"input":100,"output":0}}
"#,
        )
        .unwrap();
        std::fs::write(
            child_dir.join("child.jsonl"),
            format!(
                r#"{{"type":"session","version":3,"id":"child","timestamp":"2026-08-08T00:00:01.000Z","cwd":"/tmp/project","parentSession":{},"rlmDepth":1}}
{{"type":"message","id":"child-message","timestamp":"2026-08-08T00:00:02.000Z","message":{{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"child-response","usage":{{"input":50,"output":0}}}}}}
"#,
                paths::json_path_literal(&root_path)
            ),
        )
        .unwrap();

        let clients = ["prime-agent".to_string()];
        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let cold =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        let cold_decode_calls = sessions::prime_agent::transcript_decode_call_counts();
        assert_eq!(cold_decode_calls, (2, 0));

        let warm =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            cold_decode_calls,
            "the unchanged warm scan must reuse the safely rejected accounting record"
        );

        for messages in [cold, warm] {
            assert_eq!(messages.len(), 2);
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                150,
                "damaged child usage must not subtract the matching child from the parent"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_rejects_damaged_child_lineage_and_timestamp_cold_and_warm() {
        for damage in ["parent-value", "timestamp-value"] {
            let cache_home = tempfile::TempDir::new().unwrap();
            let source_home = tempfile::TempDir::new().unwrap();
            let _cache_env = redirect_cache_home(cache_home.path());
            let sessions_dir = source_home.path().join(".prime/agent/sessions");
            let child_dir = source_home
                .path()
                .join(".prime/agent/session-artifacts/root/sub-child");
            std::fs::create_dir_all(&sessions_dir).unwrap();
            std::fs::create_dir_all(&child_dir).unwrap();
            let root_path = sessions_dir.join("root.jsonl");
            std::fs::write(
                &root_path,
                r#"{"type":"session","version":3,"id":"root","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-response","usage":{"input":150,"output":0}}}
{"type":"child_usage_attributed","id":"usage-1","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{"input":50,"output":0},"aggregateUsage":{"input":150,"output":0}}
"#,
            )
            .unwrap();

            let child_path = child_dir.join(format!("{damage}.jsonl"));
            let clean_parent = paths::json_path_literal(&root_path);
            let mut child = Vec::new();
            if damage == "parent-value" {
                child.extend_from_slice(b"{\"type\":\"session\",\"version\":3,\"id\":\"child\",\"cwd\":\"/tmp/project\",\"parentSession\":");
                child.extend_from_slice(
                    clean_parent
                        .as_bytes()
                        .get(0..clean_parent.len() - 1)
                        .unwrap(),
                );
                child.extend_from_slice(b"\xff\",\"rlmDepth\":1}\n");
            } else {
                child.extend_from_slice(format!("{{\"type\":\"session\",\"version\":3,\"id\":\"child\",\"cwd\":\"/tmp/project\",\"parentSession\":{clean_parent},\"rlmDepth\":1}}\n").as_bytes());
            }
            if damage == "timestamp-value" {
                child.extend_from_slice(b"{\"type\":\"message\",\"id\":\"child-message\",\"timestamp\":\"2026-08-08T00:00:0\xffZ\",\"message\":{\"role\":\"assistant\",\"provider\":\"anthropic\",\"model\":\"claude-opus-5\",\"usage\":{\"input\":50,\"output\":0}}}\n");
            } else {
                child.extend_from_slice(b"{\"type\":\"message\",\"id\":\"child-message\",\"timestamp\":\"2026-08-08T00:00:02.000Z\",\"message\":{\"role\":\"assistant\",\"provider\":\"anthropic\",\"model\":\"claude-opus-5\",\"usage\":{\"input\":50,\"output\":0}}}\n");
            }
            std::fs::write(child_path, child).unwrap();

            let clients = ["prime-agent".to_string()];
            sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
            let cold = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &clients,
                None,
            );
            let cold_calls = sessions::prime_agent::transcript_decode_call_counts();
            assert_eq!(cold_calls, (2, 0), "{damage}");
            let warm = parse_all_messages_with_pricing(
                source_home.path().to_str().unwrap(),
                &clients,
                None,
            );
            assert_eq!(
                sessions::prime_agent::transcript_decode_call_counts(),
                (3, 0),
                "{damage}: warm scan may revalidate the intentionally empty child, but must reuse the parent"
            );

            for messages in [cold, warm] {
                assert_eq!(messages.len(), 1, "{damage}");
                assert_eq!(messages[0].tokens.input, 150, "{damage}");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_escaped_replacement_lineage_key_is_safe_cold_and_warm() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = source_home.path().join(".prime/agent/sessions");
        let child_dir = source_home
            .path()
            .join(".prime/agent/session-artifacts/root/sub-child");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();
        let root_path = sessions_dir.join("root.jsonl");
        std::fs::write(
            &root_path,
            r#"{"type":"session","version":3,"id":"root","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","usage":{"input":150,"output":0}}}
{"type":"child_usage_attributed","id":"usage-1","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{"input":50,"output":0},"aggregateUsage":{"input":150,"output":0}}
"#,
        )
        .unwrap();
        let clean_parent = paths::json_path_literal(&root_path);
        std::fs::write(
            child_dir.join("child.jsonl"),
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"child\",\"cwd\":\"/tmp/project\",\"unrelated\\uD800\":true,\"parentSession\":{clean_parent},\"rlmDep\\uFFFDth\":1}}\n{{\"type\":\"message\",\"id\":\"child-message\",\"timestamp\":\"2026-08-08T00:00:02.000Z\",\"message\":{{\"role\":\"assistant\",\"provider\":\"anthropic\",\"model\":\"claude-opus-5\",\"usage\":{{\"input\":50,\"output\":0}}}}}}\n"
            ),
        )
        .unwrap();

        let clients = ["prime-agent".to_string()];
        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let cold =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            (2, 0)
        );
        let warm =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            (3, 0),
            "the rejected child may be revalidated, but the parent stays warm"
        );
        for messages in [cold, warm] {
            assert_eq!(messages.len(), 1, "only the parent aggregate is emitted");
            assert_eq!(messages[0].session_id, "root");
            assert_eq!(messages[0].tokens.input, 150);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_dropped_damaged_usage_keeps_later_adjustment_aligned_cold_and_warm() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = source_home.path().join(".prime/agent/sessions");
        let child_dir = source_home
            .path()
            .join(".prime/agent/session-artifacts/root/sub-child");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();
        let root_path = sessions_dir.join("root.jsonl");
        std::fs::write(
            &root_path,
            r#"{"type":"session","version":3,"id":"root","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"damaged","timestamp":"2026-08-08T00:00:00.500Z","message":{"role":"assistant","provider":"anthropic","model":"damaged-model","responseId":"damaged-response","usage":{"in�put":999,"output":0}}}
{"type":"message","id":"valid","timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"valid-model","responseId":"valid-response","usage":{"input":20,"output":0}}}
{"type":"child_usage_attributed","id":"usage-valid","timestamp":"2026-08-08T00:00:02.000Z","targetId":"valid","childUsage":{"input":3,"output":0},"aggregateUsage":{"input":20,"output":0}}
"#,
        )
        .unwrap();
        std::fs::write(
            child_dir.join("child.jsonl"),
            format!(
                r#"{{"type":"session","version":3,"id":"child","timestamp":"2026-08-08T00:00:01.500Z","cwd":"/tmp/project","parentSession":{},"rlmDepth":1}}
{{"type":"message","id":"child-message","timestamp":"2026-08-08T00:00:02.000Z","message":{{"role":"assistant","provider":"anthropic","model":"child-model","responseId":"child-response","usage":{{"input":3,"output":0}}}}}}
"#,
                paths::json_path_literal(&root_path)
            ),
        )
        .unwrap();

        let clients = ["prime-agent".to_string()];
        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let cold =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        let cold_decode_calls = sessions::prime_agent::transcript_decode_call_counts();
        assert_eq!(cold_decode_calls, (2, 0));
        let warm =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            cold_decode_calls,
            "the unchanged warm scan must reuse aligned messages and accounting"
        );

        for messages in [cold, warm] {
            assert_eq!(messages.len(), 2);
            assert!(!messages
                .iter()
                .any(|message| message.model_id == "damaged-model"));
            assert_eq!(
                messages
                    .iter()
                    .find(|message| message.model_id == "valid-model")
                    .unwrap()
                    .tokens
                    .input,
                17,
                "the later valid parent must retain its child-usage adjustment"
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                20
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_warm_cache_preserves_distinct_invalid_utf8_ids() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = source_home.path().join(".prime/agent/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let source_path = sessions_dir.join("damaged-ids.jsonl");
        let mut source = std::fs::File::create(&source_path).unwrap();
        use std::io::Write as _;
        source
            .write_all(
                b"{\"type\":\"session\",\"version\":3,\"id\":\"root\",\"cwd\":\"/tmp/project\"}\n",
            )
            .unwrap();
        source
            .write_all(b"{\"type\":\"message\",\"id\":\"assistant-\xff\",\"timestamp\":\"2026-08-08T00:00:01Z\",\"message\":{\"role\":\"assistant\",\"provider\":\"anthropic\",\"model\":\"claude-opus-5\",\"usage\":{\"input\":10,\"output\":5}}}\n")
            .unwrap();
        source
            .write_all(b"{\"type\":\"message\",\"id\":\"assistant-\xfe\",\"timestamp\":\"2026-08-08T00:00:01Z\",\"message\":{\"role\":\"assistant\",\"provider\":\"anthropic\",\"model\":\"claude-opus-5\",\"usage\":{\"input\":10,\"output\":5}}}\n")
            .unwrap();
        source.flush().unwrap();
        drop(source);

        let clients = ["prime-agent".to_string()];
        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let cold =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        let cold_calls = sessions::prime_agent::transcript_decode_call_counts();
        assert_eq!(cold_calls, (1, 0));

        let warm =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            cold_calls,
            "the warm scan must reuse the two distinct cached records"
        );

        for messages in [cold, warm] {
            assert_eq!(messages.len(), 2);
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                20
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.output)
                    .sum::<i64>(),
                10
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_warm_cache_hashes_unsampled_semantic_rewrite() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = source_home.path().join(".prime/agent/sessions");
        let child_dir = source_home
            .path()
            .join(".prime/agent/session-artifacts/legacy/sub-child");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();
        let source_path = sessions_dir.join("legacy.jsonl");
        let child_path = child_dir.join("child.jsonl");
        let old_contents = large_prime_contents(120, 20);
        let new_contents = large_prime_contents(240, 40);
        assert_eq!(old_contents.len(), new_contents.len());
        assert_eq!(&old_contents[..4_096], &new_contents[..4_096]);
        assert_eq!(&old_contents[23_976..], &new_contents[23_976..]);
        std::fs::write(&source_path, old_contents).unwrap();
        std::fs::write(
            &child_path,
            format!(
                r#"{{"type":"session","version":3,"id":"child","timestamp":"2026-08-08T00:00:01.000Z","cwd":"/tmp/project","parentSession":{},"rlmDepth":1}}
{{"type":"message","id":"child-message","parentId":null,"timestamp":"2026-08-08T00:00:02.000Z","message":{{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"child-response","usage":{{"input":40,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":40}}}}}}
"#,
                paths::json_path_literal(&source_path)
            ),
        )
        .unwrap();

        let clients = ["prime-agent".to_string()];
        let established =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            established
                .iter()
                .map(|message| message.tokens.input)
                .sum::<i64>(),
            160
        );

        let original_modified = std::fs::metadata(&source_path).unwrap().modified().unwrap();
        std::fs::write(&source_path, new_contents).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&source_path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(original_modified))
            .unwrap();

        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let warm =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            (1, 0),
            "the rewritten root is decoded once while the unchanged child stays decode-free"
        );

        let (root_messages, root_accounting) =
            sessions::prime_agent::parse_prime_agent_file_with_accounting(&source_path);
        let (child_messages, child_accounting) =
            sessions::prime_agent::parse_prime_agent_file_with_accounting(&child_path);
        let expected_cold = sessions::prime_agent::reconcile_prime_agent_messages(
            root_messages.into_iter().chain(child_messages).collect(),
            &[root_accounting, child_accounting],
        );
        assert_eq!(warm, expected_cold);
        assert_eq!(
            warm.iter().map(|message| message.tokens.input).sum::<i64>(),
            240,
            "stale accounting would fail to subtract the rewritten 40-token child aggregate"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_retries_when_source_changes_before_combined_parse() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = source_home.path().join(".prime/agent/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let source_path = sessions_dir.join("parse-race.jsonl");
        std::fs::write(&source_path, large_prime_contents(120, 20)).unwrap();

        let clients = ["prime-agent".to_string()];
        let established =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(established[0].tokens.input, 120);

        std::fs::write(&source_path, large_prime_contents(360, 60)).unwrap();
        sessions::prime_agent::schedule_stable_parse_test_rewrite(
            &source_path,
            large_prime_contents(480, 80),
        );
        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let rebuilt =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(rebuilt[0].tokens.input, 480);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            (2, 0),
            "the first parse belongs to a different pre-parse fingerprint and must be retried"
        );

        let identity = message_cache::CacheIdentity::for_client(ClientId::PrimeAgent);
        let cached = message_cache::SourceMessageCache::load();
        let entry = cached.get(identity, &source_path).unwrap();
        assert_eq!(
            entry.fingerprint,
            message_cache::SourceFingerprint::from_path(&source_path).unwrap()
        );
        assert_eq!(entry.messages[0].tokens.input, 480);
        assert!(entry.prime_accounting.is_some());

        let decode_calls = sessions::prime_agent::transcript_decode_call_counts();
        let warm =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(warm[0].tokens.input, 480);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            decode_calls,
            "the exact stable retry snapshot should be a decode-free warm hit"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_legacy_cache_backfills_accounting_once() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = source_home.path().join(".prime/agent/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let source_path = sessions_dir.join("legacy.jsonl");
        std::fs::write(
            &source_path,
            r#"{"type":"session","version":3,"id":"legacy","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","parentId":null,"timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-response","usage":{"input":120,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":130}}}
{"type":"child_usage_attributed","id":"usage-1","parentId":"parent","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{"input":20,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":20},"aggregateUsage":{"input":120,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":130},"origin":"spawn_task"}
"#,
        )
        .unwrap();

        // Reproduce a successfully migrated v4 entry: messages and the exact
        // fingerprint survive, while the newly-added Prime accounting payload
        // is absent until the next scan backfills it.
        let identity = message_cache::CacheIdentity::for_client(ClientId::PrimeAgent);
        let messages = sessions::prime_agent::parse_prime_agent_file(&source_path);
        let legacy_fingerprint =
            match message_cache::SourceFingerprint::check_path_samples_only(&source_path, None)
                .unwrap()
            {
                message_cache::FingerprintStatus::Changed(fingerprint) => fingerprint,
                message_cache::FingerprintStatus::Unchanged => unreachable!(),
            };
        let mut cache = message_cache::SourceMessageCache::default();
        cache.insert(message_cache::CachedSourceEntry::new(
            identity,
            &source_path,
            legacy_fingerprint,
            messages,
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();

        let clients = ["prime-agent".to_string()];
        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let first =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        let first_calls = sessions::prime_agent::transcript_decode_call_counts();
        assert_eq!(first_calls, (1, 1));
        assert_eq!(first[0].tokens.input, 120);

        let second =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            first_calls
        );
        assert_eq!(second[0].tokens.input, 120);
        assert!(message_cache::SourceMessageCache::load()
            .get(identity, &source_path)
            .unwrap()
            .prime_accounting
            .is_some());
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_legacy_backfill_rebuilds_if_source_changes_during_read() {
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions_dir = source_home.path().join(".prime/agent/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let source_path = sessions_dir.join("legacy-race.jsonl");

        let old_contents = large_prime_contents(120, 20);
        let new_contents = large_prime_contents(240, 40);
        assert_eq!(old_contents.len(), new_contents.len());
        assert_eq!(&old_contents[..4_096], &new_contents[..4_096]);
        assert_eq!(&old_contents[23_976..], &new_contents[23_976..]);
        std::fs::write(&source_path, &old_contents).unwrap();

        let identity = message_cache::CacheIdentity::for_client(ClientId::PrimeAgent);
        let messages = sessions::prime_agent::parse_prime_agent_file(&source_path);
        let mut cache = message_cache::SourceMessageCache::default();
        cache.insert(message_cache::CachedSourceEntry::new(
            identity,
            &source_path,
            message_cache::SourceFingerprint::from_path(&source_path).unwrap(),
            messages,
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();

        sessions::prime_agent::schedule_accounting_backfill_test_rewrite(
            &source_path,
            new_contents,
        );
        sessions::prime_agent::reset_transcript_decode_call_counts(source_home.path());
        let clients = ["prime-agent".to_string()];
        let rebuilt =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        let rebuild_calls = sessions::prime_agent::transcript_decode_call_counts();
        assert_eq!(rebuild_calls, (1, 1));
        assert_eq!(rebuilt[0].tokens.input, 240);

        let warm =
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None);
        assert_eq!(
            sessions::prime_agent::transcript_decode_call_counts(),
            rebuild_calls
        );
        assert_eq!(warm[0].tokens.input, 240);
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_concurrent_equal_children_are_counted_once() {
        // Two children of the same parent spent identical tokens and finished in
        // the same millisecond, so no timestamp separates one child's response
        // from the other's attribution. Both must still be paired off: keeping
        // the aggregate parent while also counting both transcripts would report
        // their usage twice.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions = source_home.path().join(".prime/agent/sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        let root_path = sessions.join("a-root.jsonl");
        std::fs::write(
            &root_path,
            r#"{"type":"session","version":3,"id":"root","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","parentId":null,"timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-response","usage":{"input":300,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":300}}}
{"type":"child_usage_attributed","id":"usage-a","parentId":"parent","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{"input":100,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":100},"aggregateUsage":{"input":200,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":200},"origin":"spawn_task"}
{"type":"child_usage_attributed","id":"usage-b","parentId":"usage-a","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{"input":100,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":100},"aggregateUsage":{"input":300,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":300},"origin":"spawn_task"}
"#,
        )
        .unwrap();
        for child in ["sub-a", "sub-b"] {
            let child_dir = source_home
                .path()
                .join(".prime/agent/session-artifacts/a-root")
                .join(child);
            std::fs::create_dir_all(&child_dir).unwrap();
            std::fs::write(
                child_dir.join("child.jsonl"),
                format!(
                    r#"{{"type":"session","version":3,"id":"{child}","timestamp":"2026-08-08T00:00:01.500Z","cwd":"/tmp/project","parentSession":{},"rlmDepth":1}}
{{"type":"message","id":"child-message","parentId":null,"timestamp":"2026-08-08T00:00:02.000Z","message":{{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"{child}-response","usage":{{"input":100,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":100}}}}}}
"#,
                    paths::json_path_literal(&root_path)
                ),
            )
            .unwrap();
        }

        let clients = ["prime-agent".to_string()];
        for messages in [
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None),
            // Warm source-cache lane must agree with the cold parse exactly.
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None),
        ] {
            assert_eq!(messages.len(), 3);
            // 100 own parent usage plus the two 100-token children, each counted
            // once from its own transcript.
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                300
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_colliding_attribution_ids_do_not_cross_lineages() {
        // Prime mints attribution ids as `randomUUID().slice(0, 8)` and only
        // checks them against the session it is writing, so two unrelated
        // sessions can carry the same id. Resolving one lineage's child must
        // not mark the other lineage's attribution as accounted for.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions = source_home.path().join(".prime/agent/sessions");
        let child_dir = source_home
            .path()
            .join(".prime/agent/session-artifacts/a-lineage/sub-a");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();

        let lineage_a = sessions.join("a-lineage.jsonl");
        std::fs::write(
            &lineage_a,
            r#"{"type":"session","version":3,"id":"parent-a","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","parentId":null,"timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-a-response","usage":{"input":120,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":120}}}
{"type":"child_usage_attributed","id":"deadbeef","parentId":"parent","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent","childUsage":{"input":20,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":20},"aggregateUsage":{"input":120,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":120},"origin":"spawn_task"}
"#,
        )
        .unwrap();
        std::fs::write(
            child_dir.join("child.jsonl"),
            format!(
                r#"{{"type":"session","version":3,"id":"child-a","timestamp":"2026-08-08T00:00:01.500Z","cwd":"/tmp/project","parentSession":{},"rlmDepth":1}}
{{"type":"message","id":"child-message","parentId":null,"timestamp":"2026-08-08T00:00:02.001Z","message":{{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"child-a-response","usage":{{"input":20,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":20}}}}}}
"#,
                paths::json_path_literal(&lineage_a)
            ),
        )
        .unwrap();
        // Same 8-hex id, unrelated session, and its child transcript is gone.
        std::fs::write(
            sessions.join("b-lineage.jsonl"),
            r#"{"type":"session","version":3,"id":"parent-b","timestamp":"2026-08-09T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent","parentId":null,"timestamp":"2026-08-09T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-5","responseId":"parent-b-response","usage":{"input":130,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":130}}}
{"type":"child_usage_attributed","id":"deadbeef","parentId":"parent","timestamp":"2026-08-09T00:00:02.000Z","targetId":"parent","childUsage":{"input":30,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":30},"aggregateUsage":{"input":130,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":130},"origin":"spawn_task"}
"#,
        )
        .unwrap();

        let clients = ["prime-agent".to_string()];
        for messages in [
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None),
            // Warm source-cache lane must agree with the cold parse exactly.
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None),
        ] {
            assert_eq!(messages.len(), 3);
            // 100 reconciled parent + 20 parsed child + 130 aggregate parent
            // whose own child was pruned.
            assert_eq!(
                messages
                    .iter()
                    .map(|message| message.tokens.input)
                    .sum::<i64>(),
                250
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_prime_agent_contested_child_is_attributed_to_the_nearest_model() {
        // Two parent responses on different models each persist an aggregate that
        // contains one 50-token child, and only the second parent's child
        // transcript survives. Both attributions are inside the tolerance window,
        // so a maximum-cardinality match could reduce either aggregate and leave
        // the global total intact -- but pricing is applied per model after
        // reconciliation, so the wrong choice moves cost between models.
        let cache_home = tempfile::TempDir::new().unwrap();
        let source_home = tempfile::TempDir::new().unwrap();
        let _cache_env = redirect_cache_home(cache_home.path());
        let sessions = source_home.path().join(".prime/agent/sessions");
        let child_dir = source_home
            .path()
            .join(".prime/agent/session-artifacts/parent/sub-child");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();

        let parent_path = sessions.join("parent.jsonl");
        std::fs::write(
            &parent_path,
            r#"{"type":"session","version":3,"id":"parent","timestamp":"2026-08-08T00:00:00.000Z","cwd":"/tmp/project","rlmDepth":0}
{"type":"message","id":"parent-a","parentId":null,"timestamp":"2026-08-08T00:00:01.000Z","message":{"role":"assistant","provider":"anthropic","model":"model-a","responseId":"parent-response-a","usage":{"input":150,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":150}}}
{"type":"child_usage_attributed","id":"00000000","parentId":"parent-a","timestamp":"2026-08-08T00:00:02.000Z","targetId":"parent-a","childUsage":{"input":50,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":50},"aggregateUsage":{"input":150,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":150},"origin":"spawn_task"}
{"type":"message","id":"parent-b","parentId":"00000000","timestamp":"2026-08-08T00:00:01.500Z","message":{"role":"assistant","provider":"anthropic","model":"model-b","responseId":"parent-response-b","usage":{"input":150,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":150}}}
{"type":"child_usage_attributed","id":"ffffffff","parentId":"parent-b","timestamp":"2026-08-08T00:00:02.002Z","targetId":"parent-b","childUsage":{"input":50,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":50},"aggregateUsage":{"input":150,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":150},"origin":"spawn_task"}
"#,
        )
        .unwrap();
        std::fs::write(
            child_dir.join("child.jsonl"),
            format!(
                r#"{{"type":"session","version":3,"id":"child","timestamp":"2026-08-08T00:00:01.600Z","cwd":"/tmp/project","parentSession":{},"rlmDepth":1}}
{{"type":"message","id":"child-message","parentId":null,"timestamp":"2026-08-08T00:00:02.002Z","message":{{"role":"assistant","provider":"anthropic","model":"child-model","responseId":"child-response","usage":{{"input":50,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":50}}}}}}
"#,
                paths::json_path_literal(&parent_path)
            ),
        )
        .unwrap();

        let clients = ["prime-agent".to_string()];
        for messages in [
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None),
            // The warm source-cache lane must produce the same per-model rows,
            // not just the same total.
            parse_all_messages_with_pricing(source_home.path().to_str().unwrap(), &clients, None),
        ] {
            let mut per_model: std::collections::HashMap<String, i64> =
                std::collections::HashMap::new();
            for message in &messages {
                *per_model.entry(message.model_id.clone()).or_default() += message.tokens.input;
            }
            assert_eq!(per_model.get("model-a").copied(), Some(150));
            assert_eq!(per_model.get("model-b").copied(), Some(100));
            assert_eq!(per_model.get("child-model").copied(), Some(50));
            assert_eq!(per_model.values().sum::<i64>(), 300);
        }
    }

    #[test]
    fn test_retain_for_requested_clients_gjc_superset_of_9router() {
        let gjc_requested: HashSet<&str> = HashSet::from(["gjc"]);
        // Bridge messages carry client="9router"; requesting "gjc" retains
        // them (9router data IS gjc-format, so gjc is a superset request).
        assert!(retain_for_requested_clients(
            "9router",
            "deepseek-ai/deepseek-v4-flash",
            "nvidia",
            &gjc_requested
        ));
        // --client 9router retains bridge-stamped messages…
        let ninerouter_requested: HashSet<&str> = HashSet::from(["9router"]);
        assert!(retain_for_requested_clients(
            "9router",
            "deepseek-ai/deepseek-v4-flash",
            "nvidia",
            &ninerouter_requested
        ));
        // …but must NOT retain native gjc messages: the alias is one-way
        // (gjc is the superset request, 9router is the narrow one).
        assert!(!retain_for_requested_clients(
            "gjc",
            "claude-sonnet-4",
            "anthropic",
            &ninerouter_requested
        ));
        // Unrelated clients still filtered out.
        assert!(!retain_for_requested_clients(
            "claude",
            "gpt-4o",
            "openai",
            &gjc_requested
        ));
    }

    #[test]
    fn test_filter_messages_preserves_pi_9router_when_no_duplicate() {
        let messages = vec![
            UnifiedMessage::new(
                "pi",
                "deepseek_v4_flash_free",
                "9router",
                "session-1",
                1783412353188,
                TokenBreakdown::default(),
                0.0,
            ),
            UnifiedMessage::new(
                "9router",
                "deepseek-ai/deepseek-v4-flash",
                "nvidia",
                "session-2",
                1783412353188,
                TokenBreakdown {
                    input: 100,
                    output: 50,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                },
                0.05,
            ),
        ];
        // Without verified cross-source dedup, both messages are preserved.
        let options = ReportOptions::default();
        let filtered: Vec<_> = messages
            .into_iter()
            .filter(|message| message_passes_report_filter(message, &options))
            .collect();
        assert_eq!(filtered.len(), 2);
    }

    /// The year filter compares the prefix in place rather than allocating
    /// `format!("{year}-")` per message. The separator is load-bearing: without
    /// it a truncated year like `202` would swallow every year it prefixes.
    #[test]
    fn year_filter_matches_on_the_full_year_and_its_separator() {
        let dated = |date: &str| {
            let mut message = UnifiedMessage::new(
                "synthetic",
                "gpt-4o",
                "openai",
                "session-1",
                0,
                TokenBreakdown::default(),
                0.0,
            );
            message.date = date.to_string();
            message
        };

        let options = ReportOptions {
            year: Some("2026".to_string()),
            ..Default::default()
        };

        assert!(message_passes_report_filter(&dated("2026-01-01"), &options));
        assert!(message_passes_report_filter(&dated("2026-12-31"), &options));
        assert!(!message_passes_report_filter(
            &dated("2025-12-31"),
            &options
        ));
        assert!(!message_passes_report_filter(
            &dated("2027-01-01"),
            &options
        ));

        // A partial year must not match the years it is a prefix of.
        let truncated = ReportOptions {
            year: Some("202".to_string()),
            ..Default::default()
        };
        assert!(!message_passes_report_filter(
            &dated("2026-01-01"),
            &truncated
        ));
    }

    #[test]
    fn test_headless_root_overrides_codex_session_meta_agent() {
        // A headless capture whose `session_meta` omits `source: "exec"` is
        // bucketed as an interactive thread by the parser; the headless root
        // must still label it as a `codex exec` run.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("codex").join("run.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            concat!(
                r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"capture","model_provider":"openai","cwd":"/repo"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-01T00:00:01Z","type":"turn_context","payload":{"model":"gpt-5.2"}}"#,
                "\n",
                r#"{"timestamp":"2026-01-01T00:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3},"last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}}}"#,
                "\n"
            ),
        )
        .unwrap();

        let mut messages = sessions::codex::parse_codex_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent.as_deref(),
            Some(sessions::codex::CODEX_DEFAULT_AGENT)
        );

        let is_headless = super::is_headless_path(&path, &[root.path().to_path_buf()]);
        super::apply_headless_agent(&mut messages[0], is_headless);

        assert_eq!(
            messages[0].agent.as_deref(),
            Some(sessions::codex::CODEX_HEADLESS_AGENT)
        );
    }

    #[test]
    fn test_headless_root_only_fills_missing_agents_for_other_clients() {
        let message = |client: &str, agent: Option<&str>| {
            UnifiedMessage::new_with_agent(
                client,
                "model",
                "provider",
                "session",
                0,
                TokenBreakdown::default(),
                0.0,
                agent.map(str::to_string),
            )
        };

        let mut labeled = message("mcode", Some("planner"));
        super::apply_headless_agent(&mut labeled, true);
        assert_eq!(labeled.agent.as_deref(), Some("planner"));

        let mut unlabeled = message("mcode", None);
        super::apply_headless_agent(&mut unlabeled, true);
        assert_eq!(unlabeled.agent.as_deref(), Some("headless"));

        let mut outside_root = message("codex", Some(sessions::codex::CODEX_DEFAULT_AGENT));
        super::apply_headless_agent(&mut outside_root, false);
        assert_eq!(
            outside_root.agent.as_deref(),
            Some(sessions::codex::CODEX_DEFAULT_AGENT)
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_mcode_scans_local_sqlite_and_deduplicates_with_headless_stream() {
        let cache = tempfile::tempdir().unwrap();
        let _env = redirect_cache_home(cache.path());
        let home = tempfile::tempdir().unwrap();

        // 1. Headless stream containing turn-1 (overlaps SQLite)
        let headless_dir = home.path().join(".config/tokens/headless/mcode");
        std::fs::create_dir_all(&headless_dir).unwrap();
        std::fs::write(
            headless_dir.join("run.jsonl"),
            concat!(
                r#"{"type":"message","message":{"turnId":"turn-1","role":"assistant","timestamp":1796888879620,"usage":{"inputTokens":1000,"outputTokens":200,"cacheReadTokens":300,"cacheWriteTokens":0}}}"#,
                "\n",
                r#"{"schemaVersion":1,"type":"exec.result","sessionId":"mvs_1","turnId":"turn-1","status":"succeeded","model":{"providerId":"minimax","modelId":"MiniMax-M2.5"},"durationMs":10}"#,
                "\n"
            ),
        )
        .unwrap();

        // 2. Local runtime SQLite containing turn-1 (duplicate) and turn-2 (desktop-only)
        let db_path = home.path().join(".minimax/v2/sqlite/runtime-state.sqlite");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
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
        conn.execute(
            "INSERT INTO local_runtime_token_usage (session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd) VALUES ('mvs_1', 'mavis', 'pi-agent', 'turn-1', 'minimax/MiniMax-M2.5', 1796888879620, 1000, 200, 17, 300, 0, 0.12)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_runtime_token_usage (session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd) VALUES ('mvs_2', 'mavis', 'pi-agent', 'turn-2', 'custom_provider:magpie/trae-cn~minimax-m4-max', 1796888900000, 4000, 500, 0, 1000, 0, 0.0)",
            [],
        )
        .unwrap();
        drop(conn);

        // Cold scan and warm cached scan must both return 2 deduplicated messages.
        for _ in 0..2 {
            let messages = parse_all_messages_with_pricing(
                home.path().to_str().unwrap(),
                &["mcode".to_string()],
                None,
            );
            assert_eq!(messages.len(), 2);
            let total_input: i64 = messages.iter().map(|m| m.tokens.input).sum();
            let total_output: i64 = messages.iter().map(|m| m.tokens.output).sum();
            let total_cache_read: i64 = messages.iter().map(|m| m.tokens.cache_read).sum();
            assert_eq!(total_input, 5000);
            assert_eq!(total_output, 700);
            assert_eq!(total_cache_read, 1300);
            let shared = messages.iter().find(|m| m.session_id == "mvs_1").unwrap();
            assert_eq!(shared.tokens.reasoning, 17);
            assert_eq!(shared.cost_source, sessions::CostSource::ProviderReported);
            assert_eq!(shared.cost, 0.12);
            assert!(messages
                .iter()
                .any(|m| m.session_id == "mvs_2" && m.model_id == "minimax-m4-max"));
        }
    }
}
