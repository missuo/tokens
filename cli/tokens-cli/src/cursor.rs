mod billing;
mod cli_auth;
#[cfg(target_os = "macos")]
mod desktop;

use crate::{t, tr};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

/// Timeout for every Cursor HTTP request. Picked to bound the worst case for
/// auto-sync (which runs synchronously before local reports and the TUI) while
/// still tolerating routine API latency. If the network is hung, the report
/// proceeds against cached data after this timeout instead of stalling forever.
/// Explicit `tokens cursor sync` overrides this for the usage-CSV download
/// with [`CURSOR_EXPLICIT_SYNC_TIMEOUT`].
const CURSOR_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Per-request timeout for the usage-CSV download during an explicit
/// `tokens cursor sync`. Large accounts export CSVs that take well over the
/// default [`CURSOR_HTTP_TIMEOUT`] to generate and stream (issue #1175); the
/// user asked for the sync, so waiting longer beats failing fast.
const CURSOR_EXPLICIT_SYNC_TIMEOUT: Duration = Duration::from_secs(120);

/// The Cursor client's builder, split out of `build_cursor_http_client` so a
/// test can assert which TLS backend it ends up on.
///
/// cursor.com sits behind Vercel bot protection that fingerprints the TLS
/// ClientHello, and rustls' hello is on the block list — since #1138 moved the
/// workspace to rustls, `cursor login` / `cursor sync` have received a
/// challenge page instead of the API response (#1250). This is the one client
/// that asks for the platform's own TLS stack: Security.framework on macOS,
/// schannel on Windows, OpenSSL on Linux. Every other client stays on rustls
/// through `tokens_core::http`.
fn cursor_http_client_builder() -> reqwest::ClientBuilder {
    #[allow(clippy::disallowed_methods)]
    let builder = reqwest::Client::builder().timeout(CURSOR_HTTP_TIMEOUT);

    // Android is excluded from `native-tls` in crates/tokens-cli/Cargo.toml,
    // because openssl-src builds Android with `no-stdio` and that leaves
    // OpenSSL unable to read a CA file at all. Keep this predicate textually
    // identical to the manifest's; `tests/tls_policy.rs` checks that it is.
    // The cost is that Cursor login stays broken on Android, where it reports
    // itself as an expired session (see `sync_cursor_usage`).
    #[cfg(not(target_os = "android"))]
    let builder = builder.use_native_tls();

    builder
}

fn build_cursor_http_client() -> Result<reqwest::Client> {
    cursor_http_client_builder()
        .build()
        .context(t!("top.cursor.buildHttpClient"))
}

fn home_dir() -> Result<PathBuf> {
    crate::paths::home_dir().context(t!("top.cursor.noHomeDir"))
}

fn cursor_credentials_path() -> PathBuf {
    crate::paths::get_config_dir().join("cursor-credentials.json")
}

fn old_cursor_credentials_path(home_dir: &Path) -> PathBuf {
    home_dir.join(".tokens/cursor-credentials.json")
}

fn cursor_cache_dir() -> PathBuf {
    crate::paths::get_config_dir().join("cursor-cache")
}

fn old_cursor_cache_dir(home_dir: &Path) -> PathBuf {
    home_dir.join(".tokens/cursor-cache")
}

const USAGE_EVENTS_JSON_ENDPOINT: &str =
    "https://cursor.com/api/dashboard/get-filtered-usage-events";
const USAGE_SUMMARY_ENDPOINT: &str = "https://cursor.com/api/usage-summary";

/// Number of usage events requested per page from the JSON endpoint. The
/// endpoint paginates, so the fetcher walks pages until it has collected
/// `totalUsageEventsCount` events (or a page comes back short/empty).
const CURSOR_JSON_PAGE_SIZE: usize = 1000;
const CURSOR_JSON_CONCURRENCY: usize = 4;

/// Hard ceiling on pages walked in one fetch, so a server that keeps returning
/// full pages (or a mis-reported total) can't spin forever. At the page size
/// above this admits up to half a million events.
const CURSOR_MAX_JSON_PAGES: usize = 500;

/// How far back of already-cached history an incremental sync re-fetches.
///
/// Cursor keeps revising an event for a while after it lands — the token counts
/// grow and the metered cents follow. Refetching the last hour means those
/// corrections are collected rather than frozen at whatever the first snapshot
/// said.
const CURSOR_USAGE_CORRECTION_WINDOW_MS: i64 = 60 * 60 * 1000;

/// Slack for the local clock running ahead of Cursor's. Subtracted from the
/// window above so a fast clock cannot skip events recorded "before" the
/// watermark it computed.
const CURSOR_USAGE_CLOCK_SKEW_MS: i64 = 5 * 60 * 1000;

/// The dashboard request body. `startDate` is only sent for an incremental
/// sync; omitting it asks for the full history, which is what a cold cache
/// needs. A server that ignored the bound would simply return everything, and
/// the merge would still produce the right cache — only the time saving is lost.
fn usage_events_request_body(
    page: usize,
    page_size: usize,
    sync_start: Option<i64>,
) -> serde_json::Value {
    match sync_start {
        Some(sync_start) => serde_json::json!({
            "teamId": 0,
            "startDate": sync_start,
            "page": page,
            "pageSize": page_size,
        }),
        None => serde_json::json!({
            "teamId": 0,
            "page": page,
            "pageSize": page_size,
        }),
    }
}

/// The events array of a cached usage-events file, or empty when there is no
/// usable cache. A malformed cache is treated as absent: a full sync replaces
/// it, which is what should happen to a file nothing can read.
fn cached_usage_events(json_text: Option<&str>) -> Vec<serde_json::Value> {
    json_text
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|value| {
            value
                .get("usageEventsDisplay")
                .and_then(|events| events.as_array())
                .cloned()
        })
        .unwrap_or_default()
}

/// A row's identity for the merge.
///
/// `usageEventId`, when present, identifies the event itself — Cursor reports
/// one event as a series of snapshots under that id, so keying on it is what
/// lets a freshly fetched snapshot replace its cached predecessor instead of
/// being stored beside it. Without an id the row is keyed on the projection the
/// report parser treats as immutable; its token counts are part of that key, so
/// two snapshots of one id-less event do remain distinct. That is the
/// conservative direction: a kept duplicate is collapsed later by
/// `dedupe_cursor_event_snapshots`, while a wrongly merged row would be gone.
fn cursor_usage_event_identity(event: &serde_json::Value) -> String {
    if let Some(usage_event_id) = event
        .get("usageEventId")
        .and_then(|id| id.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return format!("id:{usage_event_id}");
    }

    let field = |name: &str| {
        event
            .get(name)
            .map(|value| value.to_string())
            .unwrap_or_default()
    };
    let usage = event.get("tokenUsage");
    let usage_field = |name: &str| {
        usage
            .and_then(|usage| usage.get(name))
            .map(|value| value.to_string())
            .unwrap_or_default()
    };
    format!(
        "row:{}|{}|{}|{}|{}|{}|{}",
        field("conversationId"),
        field("model"),
        field("timestamp"),
        usage_field("inputTokens"),
        usage_field("outputTokens"),
        usage_field("cacheReadTokens"),
        usage_field("cacheWriteTokens"),
    )
}

/// The newest event timestamp in `events`, in epoch ms.
///
/// Timestamps arrive as a string or a number depending on the endpoint, so both
/// are accepted. A row without a usable timestamp cannot move the watermark.
fn usage_events_watermark_ms(events: &[serde_json::Value]) -> Option<i64> {
    events
        .iter()
        .filter_map(|event| {
            let value = event.get("timestamp")?;
            value
                .as_i64()
                .or_else(|| value.as_str()?.trim().parse::<i64>().ok())
        })
        .filter(|ms| *ms > 0)
        .max()
}

/// Where an incremental sync should start fetching, given the cache's
/// watermark: back off by the correction window and the clock slack.
///
/// `None` means there is nothing to be incremental about and the caller should
/// fetch the full history.
fn incremental_sync_start_ms(cached: &[serde_json::Value]) -> Option<i64> {
    let watermark = usage_events_watermark_ms(cached)?;
    Some(
        watermark
            .saturating_sub(CURSOR_USAGE_CORRECTION_WINDOW_MS)
            .saturating_sub(CURSOR_USAGE_CLOCK_SKEW_MS)
            .max(0),
    )
}

/// Union of the cache and a freshly fetched window, incoming authoritative.
///
/// Every cached row survives unless the fetch returned a row with the same
/// identity, so an incremental fetch covering only recent history never drops
/// the rest of it. Cache order is preserved, and rows the fetch introduced are
/// appended, so the result stays stable across syncs that change nothing.
fn merge_cursor_usage_events(
    cached: Vec<serde_json::Value>,
    incoming: Vec<serde_json::Value>,
) -> Vec<serde_json::Value> {
    let (cached, incoming) = billing::reconcile_legacy(cached, incoming);

    let mut replacement: HashMap<String, serde_json::Value> = HashMap::new();
    let mut order: Vec<String> = Vec::with_capacity(incoming.len());
    for event in incoming {
        let identity = cursor_usage_event_identity(&event);
        if replacement.insert(identity.clone(), event).is_none() {
            order.push(identity);
        }
    }

    let mut merged = Vec::with_capacity(cached.len() + replacement.len());
    let mut consumed: std::collections::HashSet<String> = std::collections::HashSet::new();
    for event in cached {
        let identity = cursor_usage_event_identity(&event);
        match replacement.get(&identity) {
            Some(fresh) => {
                // Only the first cached row of an identity takes the fresh copy;
                // further cached duplicates of it are dropped rather than
                // multiplied by the replacement.
                if consumed.insert(identity) {
                    merged.push(fresh.clone());
                }
            }
            None => merged.push(event),
        }
    }
    for identity in order {
        if !consumed.contains(&identity) {
            if let Some(event) = replacement.get(&identity) {
                merged.push(event.clone());
            }
        }
    }
    merged
}

/// Cumulative ceiling on the usage-events JSON downloaded in one fetch, enforced
/// *while* each page is read rather than after it has all arrived, and counted
/// across every page so a paginated response can't sidestep it. Without it a
/// download buffers whatever the server sends for as long as the transfer is
/// allowed to run, and [`CURSOR_EXPLICIT_SYNC_TIMEOUT`] deliberately widens that
/// window to 120s — so a malformed or runaway response could grow process memory
/// for two minutes.
///
/// 64 MiB is generous for a full usage history and still bounded, holding peak
/// memory for the download to a fraction of a developer machine's RAM.
const CURSOR_MAX_JSON_BYTES: usize = 64 * 1024 * 1024;

/// Marker file touched at the end of every `sync_cursor_cache` run (even when
/// some accounts fail). Its mtime gates secondary-account freshness checks so
/// a permanently-stale secondary (expired token, removed account, network
/// partition) does not force an implicit sync on every invocation.
const CURSOR_SYNC_ATTEMPT_MARKER: &str = "usage.last-sync-attempt";

/// Cache-file extensions tokens recognizes, in preference order: JSON is the
/// current format, CSV is the legacy export still read for pre-switch caches.
const CURSOR_CACHE_EXTENSIONS: [&str; 2] = ["json", "csv"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorCredentials {
    #[serde(rename = "sessionToken")]
    pub session_token: String,
    #[serde(rename = "userId", skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "expiresAt", skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CursorCredentialsStore {
    pub version: i32,
    #[serde(rename = "activeAccountId")]
    pub active_account_id: String,
    pub accounts: HashMap<String, CursorCredentials>,
    #[serde(rename = "localAuthSource", default)]
    pub local_auth_source: LocalAuthSource,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LocalAuthSource {
    #[default]
    Auto,
    Cli,
    Desktop,
}

#[derive(Debug, Serialize)]
pub struct AccountInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(rename = "userId", skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "isActive")]
    pub is_active: bool,
}

#[derive(Debug, Serialize)]
pub struct SyncCursorResult {
    pub synced: bool,
    pub rows: usize,
    pub error: Option<String>,
}

pub fn get_cursor_credentials_path() -> Result<PathBuf> {
    Ok(cursor_credentials_path())
}

pub fn get_cursor_cache_dir() -> Result<PathBuf> {
    Ok(cursor_cache_dir())
}

fn migrate_cache_dir_from_old_path_in_home(home_dir: &Path) {
    // Same hermeticity gate as the credentials probe above: with an explicit
    // TOKENS_CONFIG_DIR this would copy the real `~/.tokens/cursor-cache` into
    // the sandbox and then `remove_dir_all` the original.
    if crate::paths::is_config_dir_overridden() {
        return;
    }
    let old_dir = old_cursor_cache_dir(home_dir);
    let new_dir = cursor_cache_dir();
    if !new_dir.exists()
        && old_dir.exists()
        && fs::create_dir_all(&new_dir).is_ok()
        && copy_dir_recursive(&old_dir, &new_dir).is_ok()
    {
        let _ = fs::remove_dir_all(&old_dir);
    }
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            fs::create_dir_all(&target)?;
            copy_dir_recursive(&path, &target)?;
        } else {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn build_cursor_headers(session_token: &str) -> reqwest::header::HeaderMap {
    use reqwest::header::HeaderValue;

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("Accept", HeaderValue::from_static("*/*"));
    headers.insert(
        "Accept-Language",
        HeaderValue::from_static("en-US,en;q=0.9"),
    );
    if let Ok(cookie) = workos_session_cookie(session_token).parse() {
        headers.insert("Cookie", cookie);
    }
    headers.insert(
        "Referer",
        HeaderValue::from_static("https://www.cursor.com/settings"),
    );
    headers.insert(
        "User-Agent",
        HeaderValue::from_static("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"),
    );
    headers
}

/// `WorkosCursorSessionToken` header value.
///
/// Bridged-OAuth subjects contain `|` (`github|12345678`). Percent-encode it
/// the same way `::` is sent as `%3A%3A`: cursor.com decodes the cookie before
/// reading the id, and a raw `|` is rejected by strict cookie parsers in front
/// of that host. JWTs are base64url and never contain `|`.
fn workos_session_cookie(session_token: &str) -> String {
    format!(
        "WorkosCursorSessionToken={}",
        session_token.replace('|', "%7C")
    )
}

/// Headers for the JSON dashboard endpoints. Adds a JSON `Content-Type` and the
/// `Origin` header the `get-filtered-usage-events` CSRF check requires on top of
/// the shared cookie/UA headers.
fn build_cursor_json_headers(session_token: &str) -> reqwest::header::HeaderMap {
    use reqwest::header::HeaderValue;

    let mut headers = build_cursor_headers(session_token);
    headers.insert("Content-Type", HeaderValue::from_static("application/json"));
    headers.insert("Origin", HeaderValue::from_static("https://cursor.com"));
    headers
}

fn atomic_write_file(path: &std::path::Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!(t!("top.cursor.invalidCachePath")))?;
    if !parent.exists() {
        fs::create_dir_all(parent)?;
    }

    let temp_name = format!(
        ".tmp-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("cursor"),
        std::process::id()
    );
    let temp_path = parent.join(temp_name);

    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp_path)?;
        file.write_all(contents.as_bytes())?;
    }

    #[cfg(not(unix))]
    {
        fs::write(&temp_path, contents)?;
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        if path.exists() {
            match fs::copy(&temp_path, path) {
                Ok(_) => {
                    let _ = fs::remove_file(&temp_path);
                }
                Err(copy_err) => {
                    let _ = fs::remove_file(&temp_path);
                    return Err(anyhow::anyhow!(tr!(
                        "top.cursor.persistFailedBothWays",
                        rename = err,
                        copy = copy_err
                    )));
                }
            }
        } else {
            let _ = fs::remove_file(&temp_path);
            return Err(err.into());
        }
    }
    Ok(())
}

fn ensure_config_dir() -> Result<()> {
    let config_dir = crate::paths::get_config_dir();

    if !config_dir.exists() {
        fs::create_dir_all(&config_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn extract_user_id_from_session_token(token: &str) -> Option<String> {
    let token = token.trim();
    if token.contains("%3A%3A") {
        let user_id = token.split("%3A%3A").next()?.trim();
        if user_id.is_empty() {
            return None;
        }
        return Some(user_id.to_string());
    }
    if token.contains("::") {
        let user_id = token.split("::").next()?.trim();
        if user_id.is_empty() {
            return None;
        }
        return Some(user_id.to_string());
    }
    None
}

/// Candidate paths for Cursor desktop `state.vscdb` (VS Code globalStorage).
///
/// Mirrors the layout used by Cursor Usage Agent on Windows, plus the standard
/// Electron/Chromium config dirs on Linux and macOS.
pub fn cursor_state_vscdb_candidates(home_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    #[cfg(target_os = "macos")]
    {
        paths.push(
            home_dir.join("Library/Application Support/Cursor/User/globalStorage/state.vscdb"),
        );
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            paths.push(
                PathBuf::from(appdata)
                    .join("Cursor")
                    .join("User/globalStorage/state.vscdb"),
            );
        }
        paths.push(home_dir.join("AppData/Roaming/Cursor/User/globalStorage/state.vscdb"));
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        paths.push(home_dir.join(".config/Cursor/User/globalStorage/state.vscdb"));
    }

    paths
}

fn find_cursor_state_vscdb(home_dir: &Path) -> Option<PathBuf> {
    cursor_state_vscdb_candidates(home_dir)
        .into_iter()
        .find(|path| path.is_file())
}

/// Read `cursorAuth/accessToken` from a Cursor `state.vscdb` SQLite DB.
pub fn read_access_token_from_state_vscdb(db_path: &Path) -> Result<String> {
    use rusqlite::{Connection, OpenFlags};

    // Keep this opener separate from sessions::utils::open_readonly_sqlite:
    // it accepts a URI string (`file:...?mode=ro`), intentionally omits
    // SQLITE_OPEN_NO_MUTEX, and adds the anyhow context needed by this CLI
    // token lookup.
    let uri = format!("file:{}?mode=ro", db_path.display());
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| tr!("top.cursor.openStateDb", path = db_path.display()))?;

    let token: String = conn
        .query_row(
            "SELECT value FROM ItemTable WHERE key = 'cursorAuth/accessToken'",
            [],
            |row| row.get(0),
        )
        .context(t!("top.cursor.accessTokenMissing"))?;

    if token.trim().is_empty() {
        anyhow::bail!(t!("top.cursor.accessTokenEmpty"));
    }
    #[cfg(target_os = "macos")]
    let token = desktop::decode(token)?;
    Ok(token)
}

/// Extract the id the `WorkosCursorSessionToken` cookie expects from a JWT `sub`.
///
/// WorkOS subjects (`user_abc`, `auth0|user_abc`, `github|user_01…`) collapse to
/// the `user_…` id. A bridged login with no WorkOS id (`github|12345678`) keeps
/// the whole subject: that is the id the dashboard matches, and the numeric tail
/// alone is not accepted.
fn user_id_from_access_token_jwt(access_token: &str) -> Result<String> {
    use base64::Engine;

    let payload_b64 = access_token
        .split('.')
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!(t!("top.cursor.invalidJwt")))?;
    let padded = match payload_b64.len() % 4 {
        2 => format!("{}==", payload_b64),
        3 => format!("{}=", payload_b64),
        _ => payload_b64.to_string(),
    };
    let bytes = base64::engine::general_purpose::URL_SAFE
        .decode(padded.as_bytes())
        .or_else(|_| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64.as_bytes())
        })
        .context(t!("top.cursor.jwtPayloadDecodeFailed"))?;
    let payload: serde_json::Value =
        serde_json::from_slice(&bytes).context(t!("top.cursor.jwtParseFailed"))?;
    let sub = payload
        .get("sub")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!(t!("top.cursor.jwtMissingSub")))?;

    cursor_user_id_from_sub(sub)
        .ok_or_else(|| anyhow::anyhow!(tr!("top.cursor.userIdUnparseable", sub = sub)))
}

/// `user_…` when the subject has one; otherwise a single `provider|id` subject.
fn cursor_user_id_from_sub(sub: &str) -> Option<String> {
    if let Some(idx) = sub.find("user_") {
        let rest = &sub[idx..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let user_id = &rest[..end];
        if user_id.len() > "user_".len() {
            return Some(user_id.to_string());
        }
    }

    // The subject is decoded from the JWT payload, then interpolated into a
    // Cookie header, so each half has to be free of header metacharacters.
    let (provider, id) = sub.split_once('|')?;
    if is_cookie_safe_subject_part(provider) && is_cookie_safe_subject_part(id) {
        Some(sub.to_string())
    } else {
        None
    }
}

fn is_cookie_safe_subject_part(part: &str) -> bool {
    !part.is_empty()
        && part.bytes().all(|byte| {
            !byte.is_ascii_control() && !matches!(byte, b' ' | b'"' | b',' | b';' | b'\\' | b'|')
        })
}

/// Build the `WorkosCursorSessionToken` cookie value from a desktop access token.
///
/// Format matches browser cookies and Cursor Usage Agent:
/// `{user_id}%3A%3A{access_token}` (`%3A%3A` is URL-encoded `::`).
pub fn session_token_from_access_token(access_token: &str) -> Result<String> {
    let user_id = user_id_from_access_token_jwt(access_token)?;
    Ok(format!("{user_id}%3A%3A{access_token}"))
}

fn read_desktop_session_token() -> Result<String> {
    let home = home_dir()?;
    let db_path = find_cursor_state_vscdb(&home)
        .ok_or_else(|| anyhow::anyhow!(t!("top.cursor.stateDbMissing")))?;
    let access_token = read_access_token_from_state_vscdb(&db_path)?;
    session_token_from_access_token(&access_token)
}

/// Explicit CLI selection never reads the desktop IDE's login.
fn read_local_cursor_session_token(source: LocalAuthSource) -> Result<String> {
    read_local_session_with(
        source,
        || cli_auth::read(&home_dir()?),
        read_desktop_session_token,
    )
}

fn read_local_session_with(
    source: LocalAuthSource,
    cli: impl FnOnce() -> Result<String>,
    desktop: impl FnOnce() -> Result<String>,
) -> Result<String> {
    match source {
        LocalAuthSource::Cli => cli(),
        LocalAuthSource::Desktop => desktop(),
        // Preserve the existing desktop selection, then support CLI-only installs.
        LocalAuthSource::Auto => desktop().or_else(|_| cli()),
    }
}

/// Save credentials while preserving an existing account label / created_at when
/// the caller does not supply a new label (used by local desktop refresh).
fn upsert_credentials(token: &str, label: Option<&str>) -> Result<String> {
    let account_id = derive_account_id(token);
    let user_id = extract_user_id_from_session_token(token);

    let mut store = load_credentials_store().unwrap_or_else(|| CursorCredentialsStore {
        version: 1,
        active_account_id: account_id.clone(),
        accounts: HashMap::new(),
        local_auth_source: LocalAuthSource::Auto,
    });

    if let Some(lbl) = label {
        let needle = lbl.trim().to_lowercase();
        if !needle.is_empty() {
            for (id, acct) in &store.accounts {
                if id == &account_id {
                    continue;
                }
                if let Some(existing_label) = &acct.label {
                    if existing_label.trim().to_lowercase() == needle {
                        anyhow::bail!(tr!("top.cursor.accountLabelExists", label = lbl));
                    }
                }
            }
        }
    }

    let existing = store.accounts.get(&account_id);
    let created_at = existing
        .map(|c| c.created_at.clone())
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
    let resolved_label = label
        .map(|s| s.to_string())
        .or_else(|| existing.and_then(|c| c.label.clone()));

    let credentials = CursorCredentials {
        session_token: token.to_string(),
        user_id,
        created_at,
        expires_at: None,
        label: resolved_label,
    };

    store.accounts.insert(account_id.clone(), credentials);

    // Switching the active account must also move the cache files, exactly like
    // `set_active_account`. `usage.json` always belongs to the active account, so
    // when the desktop login points at a different account than the stored one we
    // rename the current `usage.json` back under the old account and promote the
    // incoming account's per-account cache to `usage.json`. Without this the sync
    // reconciliation would treat the previous account's `usage.json` as the new
    // active account's and could drop the new account's only cache.
    let old_active_id = store.active_account_id.clone();
    let reconciled = if old_active_id != account_id {
        reconcile_cache_files(&old_active_id, &account_id)
    } else {
        Ok(())
    };

    // A freshly read desktop token is worth keeping even when the cache files
    // could not be moved, so the accounts are saved either way. Only point
    // `active_account_id` at the new account once its cache really is
    // `usage.json`.
    if reconciled.is_ok() {
        store.active_account_id = account_id.clone();
    }
    save_credentials_store(&store)?;
    reconciled?;
    Ok(account_id)
}

/// Best-effort: refresh credentials from the selected local CLI or desktop login.
///
/// Used before an explicit `tokens cursor sync` so tokens picks up tokens
/// refreshed by the Cursor app without requiring a manual cookie paste. Never
/// called from `tokens submit`: reading the local login can raise a macOS
/// Keychain prompt and stores a credential the user did not hand to tokens.
fn ensure_credentials_from_local_cursor() -> Result<Option<String>> {
    let source = load_credentials_store()
        .map(|store| store.local_auth_source)
        .unwrap_or_default();
    match read_local_cursor_session_token(source) {
        Ok(token) => Ok(Some(upsert_credentials(&token, None)?)),
        Err(_) => Ok(None),
    }
}

fn derive_account_id(session_token: &str) -> String {
    if let Some(user_id) = extract_user_id_from_session_token(session_token) {
        return user_id;
    }
    let mut hasher = Sha256::new();
    hasher.update(session_token.as_bytes());
    let hash = hasher.finalize();
    let hex = format!("{:x}", hash);
    format!("anon-{}", &hex[..12])
}

fn sanitize_account_id_for_filename(account_id: &str) -> String {
    let sanitized: String = account_id
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('-');
    let result = if trimmed.len() > 80 {
        &trimmed[..80]
    } else {
        trimmed
    };
    if result.is_empty() {
        "account".to_string()
    } else {
        result.to_string()
    }
}

pub fn load_credentials_store() -> Option<CursorCredentialsStore> {
    let home_dir = home_dir().ok()?;
    load_credentials_store_from_home(&home_dir)
}

fn load_credentials_store_from_home(home_dir: &Path) -> Option<CursorCredentialsStore> {
    let path = cursor_credentials_path();
    let old_path = old_cursor_credentials_path(home_dir);
    // The `~/.tokens` probe is skipped when TOKENS_CONFIG_DIR is set, per the
    // contract in tokens_core::paths: an explicit root must stay hermetic.
    // Without the gate, an isolated profile reads the user's *real*
    // credentials, copies them into the sandbox, and then deletes the
    // original — so the next unsandboxed run finds nothing and the user is
    // silently signed out of Cursor, with their token left in whatever
    // directory the sandbox happened to point at.
    let read_path = if path.exists() {
        path.clone()
    } else if !crate::paths::is_config_dir_overridden() && old_path.exists() {
        old_path
    } else {
        return None;
    };

    let content = fs::read_to_string(&read_path).ok()?;

    if let Ok(mut store) = serde_json::from_str::<CursorCredentialsStore>(&content) {
        if store.version == 1 && !store.accounts.is_empty() {
            let mut changed = false;
            if !store.accounts.contains_key(&store.active_account_id) {
                if let Some(first_id) = store.accounts.keys().next().cloned() {
                    store.active_account_id = first_id;
                    changed = true;
                }
            }
            let migrated = read_path != path;
            // Drop the legacy copy only once the new one is provably on disk.
            // The old code ignored the save's result and deleted regardless,
            // so a failed write destroyed the only copy of the token.
            if (changed || migrated) && save_credentials_store(&store).is_err() {
                return Some(store);
            }
            if migrated {
                let _ = fs::remove_file(&read_path);
            }
            return Some(store);
        }
    }

    if let Ok(single) = serde_json::from_str::<CursorCredentials>(&content) {
        let account_id = derive_account_id(&single.session_token);
        let mut accounts = HashMap::new();
        accounts.insert(account_id.clone(), single);
        let migrated = CursorCredentialsStore {
            version: 1,
            active_account_id: account_id,
            accounts,
            local_auth_source: LocalAuthSource::Auto,
        };

        if save_credentials_store(&migrated).is_ok() && read_path != path {
            let _ = fs::remove_file(&read_path);
        }
        return Some(migrated);
    }

    None
}

pub fn save_credentials_store(store: &CursorCredentialsStore) -> Result<()> {
    ensure_config_dir()?;
    let path = cursor_credentials_path();
    let json = serde_json::to_string_pretty(store)?;
    atomic_write_file(&path, &json)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }

    Ok(())
}

fn resolve_account_id(store: &CursorCredentialsStore, name_or_id: &str) -> Option<String> {
    let needle = name_or_id.trim();
    if needle.is_empty() {
        return None;
    }

    if store.accounts.contains_key(needle) {
        return Some(needle.to_string());
    }

    let needle_lower = needle.to_lowercase();
    for (id, acct) in &store.accounts {
        if let Some(label) = &acct.label {
            if label.to_lowercase() == needle_lower {
                return Some(id.clone());
            }
        }
    }

    None
}

pub fn list_accounts() -> Vec<AccountInfo> {
    let store = match load_credentials_store() {
        Some(s) => s,
        None => return vec![],
    };

    let mut accounts: Vec<AccountInfo> = store
        .accounts
        .iter()
        .map(|(id, acct)| AccountInfo {
            id: id.clone(),
            label: acct.label.clone(),
            user_id: acct.user_id.clone(),
            created_at: acct.created_at.clone(),
            is_active: id == &store.active_account_id,
        })
        .collect();

    accounts.sort_by(|a, b| {
        if a.is_active != b.is_active {
            return if a.is_active {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        let la = a.label.as_deref().unwrap_or(&a.id).to_lowercase();
        let lb = b.label.as_deref().unwrap_or(&b.id).to_lowercase();
        la.cmp(&lb)
    });

    accounts
}

pub fn find_account(name_or_id: &str) -> Option<AccountInfo> {
    let store = load_credentials_store()?;
    let resolved = resolve_account_id(&store, name_or_id)?;
    let acct = store.accounts.get(&resolved)?;

    Some(AccountInfo {
        id: resolved.clone(),
        label: acct.label.clone(),
        user_id: acct.user_id.clone(),
        created_at: acct.created_at.clone(),
        is_active: resolved == store.active_account_id,
    })
}

pub fn save_credentials(token: &str, label: Option<&str>) -> Result<String> {
    upsert_credentials(token, label)
}

pub fn remove_account(name_or_id: &str, purge_cache: bool) -> Result<()> {
    let mut store =
        load_credentials_store().ok_or_else(|| anyhow::anyhow!(t!("top.cursor.noAccounts")))?;

    let resolved = resolve_account_id(&store, name_or_id)
        .ok_or_else(|| anyhow::anyhow!(tr!("top.cursor.accountNotFound", name = name_or_id)))?;

    let was_active = resolved == store.active_account_id;

    let cache_dir = get_cursor_cache_dir()?;
    if cache_dir.exists() {
        for ext in CURSOR_CACHE_EXTENSIONS {
            let per_account = cache_dir.join(format!(
                "usage.{}.{ext}",
                sanitize_account_id_for_filename(&resolved)
            ));
            if per_account.exists() {
                if purge_cache {
                    let _ = fs::remove_file(&per_account);
                } else {
                    let _ = archive_cache_file(&per_account, &format!("usage.{}", resolved));
                }
            }
            if was_active {
                let active_file = cache_dir.join(format!("usage.{ext}"));
                if active_file.exists() {
                    if purge_cache {
                        let _ = fs::remove_file(&active_file);
                    } else {
                        let _ =
                            archive_cache_file(&active_file, &format!("usage.active.{}", resolved));
                    }
                }
            }
        }
    }

    store.accounts.remove(&resolved);

    if store.accounts.is_empty() {
        let path = get_cursor_credentials_path()?;
        if path.exists() {
            fs::remove_file(path)?;
        }
        return Ok(());
    }

    if was_active {
        if let Some(first_id) = store.accounts.keys().next().cloned() {
            for ext in CURSOR_CACHE_EXTENSIONS {
                let new_account_file = cache_dir.join(format!(
                    "usage.{}.{ext}",
                    sanitize_account_id_for_filename(&first_id)
                ));
                let active_file = cache_dir.join(format!("usage.{ext}"));
                if new_account_file.exists() {
                    let _ = fs::rename(&new_account_file, &active_file);
                }
            }
            store.active_account_id = first_id;
        }
    }

    save_credentials_store(&store)?;
    Ok(())
}

pub fn remove_all_accounts(purge_cache: bool) -> Result<()> {
    let cache_dir = get_cursor_cache_dir()?;
    if cache_dir.exists() {
        if let Ok(entries) = fs::read_dir(&cache_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("usage") && (name.ends_with(".json") || name.ends_with(".csv"))
                {
                    if purge_cache {
                        let _ = fs::remove_file(entry.path());
                    } else {
                        let _ = archive_cache_file(&entry.path(), &format!("usage.all.{}", name));
                    }
                }
            }
        }
    }

    let path = get_cursor_credentials_path()?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn set_active_account(name_or_id: &str) -> Result<()> {
    let mut store =
        load_credentials_store().ok_or_else(|| anyhow::anyhow!(t!("top.cursor.noAccounts")))?;

    let resolved = resolve_account_id(&store, name_or_id)
        .ok_or_else(|| anyhow::anyhow!(tr!("top.cursor.accountNotFound", name = name_or_id)))?;

    let old_active_id = store.active_account_id.clone();

    if resolved != old_active_id {
        // Do not record the switch when the caches could not be moved: the active
        // `usage.*` would then belong to a different account than
        // `active_account_id` claims, and the next sync would file one account's
        // usage under the other.
        reconcile_cache_files(&old_active_id, &resolved)?;
    }

    store.active_account_id = resolved;
    save_credentials_store(&store)?;

    Ok(())
}

fn reconcile_cache_files(old_account_id: &str, new_account_id: &str) -> Result<()> {
    let cache_dir = get_cursor_cache_dir()?;
    reconcile_cache_files_in_dir(&cache_dir, old_account_id, new_account_id)
}

/// Moves `usage.<ext>` back under `old_account_id` and promotes
/// `usage.<new_account_id>.<ext>` into its place, for every cache extension.
///
/// Kept `cache_dir`-relative for the same reason as [`archive_cache_file_in_dir`]:
/// so tests can point it at a temporary home.
///
/// A failure on one extension does not abort the others. Each extension is an
/// independent pair of caches, so returning early would leave the JSON cache
/// moved while the legacy CSV cache stays under the wrong account. Every failure
/// is collected and reported instead, so the caller can decline to record the
/// switch rather than pointing `active_account_id` at another account's cache.
fn reconcile_cache_files_in_dir(
    cache_dir: &Path,
    old_account_id: &str,
    new_account_id: &str,
) -> Result<()> {
    if !cache_dir.exists() {
        return Ok(());
    }

    let mut failures: Vec<String> = Vec::new();

    // Move both the current JSON cache and any legacy CSV cache so a switch
    // never strands one format under the wrong account.
    for ext in CURSOR_CACHE_EXTENSIONS {
        let active_file = cache_dir.join(format!("usage.{ext}"));
        let old_account_file = cache_dir.join(format!(
            "usage.{}.{ext}",
            sanitize_account_id_for_filename(old_account_id)
        ));
        let new_account_file = cache_dir.join(format!(
            "usage.{}.{ext}",
            sanitize_account_id_for_filename(new_account_id)
        ));

        if active_file.exists() {
            if old_account_file.exists() {
                let _ = archive_cache_file_in_dir(cache_dir, &old_account_file, old_account_id);
            }
            if let Err(err) = fs::rename(&active_file, &old_account_file) {
                failures.push(format!(
                    "could not move usage.{ext} to {}: {err}",
                    old_account_file.display()
                ));
                // `usage.{ext}` still holds the old account's data. Promoting the
                // new account's cache over it would destroy the old account's only
                // copy, so leave this extension untouched.
                continue;
            }
        }

        if new_account_file.exists() {
            if active_file.exists() {
                let _ = archive_cache_file_in_dir(cache_dir, &active_file, "usage.active");
            }
            if let Err(err) = fs::rename(&new_account_file, &active_file) {
                failures.push(tr!(
                    "top.cursor.cachePromoteFailed",
                    file = new_account_file.display(),
                    ext = ext,
                    error = err
                ));
            }
        }
    }

    if failures.is_empty() {
        return Ok(());
    }

    Err(anyhow::anyhow!(tr!(
        "top.cursor.cacheSwitchFailed",
        from = old_account_id,
        to = new_account_id,
        failures = failures.join("; ")
    )))
}

pub fn load_active_credentials() -> Option<CursorCredentials> {
    let store = load_credentials_store()?;
    store.accounts.get(&store.active_account_id).cloned()
}

fn is_cursor_usage_cache_filename(name: &str) -> bool {
    if name == "usage.csv" || name == "usage.json" {
        return true;
    }
    if name.starts_with("usage.backup") {
        return false;
    }
    let Some(stem) = name.strip_prefix("usage.").and_then(|rest| {
        rest.strip_suffix(".json")
            .or_else(|| rest.strip_suffix(".csv"))
    }) else {
        return false;
    };
    !stem.is_empty()
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

pub fn has_cursor_usage_cache_in_home(home_dir: &Path) -> bool {
    migrate_cache_dir_from_old_path_in_home(home_dir);
    let cache_dir = cursor_cache_dir();
    if !cache_dir.exists() {
        return false;
    }

    match fs::read_dir(cache_dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .any(|name| is_cursor_usage_cache_filename(&name)),
        Err(_) => false,
    }
}

pub fn is_cursor_logged_in() -> bool {
    load_active_credentials().is_some()
}

pub fn load_credentials_for(name_or_id: &str) -> Option<CursorCredentials> {
    let store = load_credentials_store()?;
    let resolved = resolve_account_id(&store, name_or_id)?;
    store.accounts.get(&resolved).cloned()
}

#[derive(Debug)]
pub struct ValidateSessionResult {
    pub valid: bool,
    pub membership_type: Option<String>,
    pub error: Option<String>,
}

pub async fn validate_cursor_session(token: &str) -> ValidateSessionResult {
    let client = match build_cursor_http_client() {
        Ok(client) => client,
        Err(e) => {
            return ValidateSessionResult {
                valid: false,
                membership_type: None,
                error: Some(tr!("top.cursor.buildHttpClientWith", error = e)),
            };
        }
    };
    let response = match client
        .get(USAGE_SUMMARY_ENDPOINT)
        .headers(build_cursor_headers(token))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            return ValidateSessionResult {
                valid: false,
                membership_type: None,
                error: Some(tr!("top.cursor.connectFailed", error = e)),
            };
        }
    };

    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        || response.status() == reqwest::StatusCode::FORBIDDEN
    {
        return ValidateSessionResult {
            valid: false,
            membership_type: None,
            error: Some(t!("top.cursor.sessionTokenExpiredInvalid").to_string()),
        };
    }

    if !response.status().is_success() {
        return ValidateSessionResult {
            valid: false,
            membership_type: None,
            error: Some(tr!(
                "top.cursor.apiReturnedStatus",
                status = response.status()
            )),
        };
    }

    let data: serde_json::Value = match response.json().await {
        Ok(d) => d,
        Err(e) => {
            return ValidateSessionResult {
                valid: false,
                membership_type: None,
                // Lead with the action the user can take; keep the parse error
                // trailing so it is still available for a bug report.
                error: Some(tr!("top.cursor.readResponseFailed", error = e)),
            };
        }
    };

    let has_billing_start = data
        .get("billingCycleStart")
        .and_then(|v| v.as_str())
        .is_some();
    let has_billing_end = data
        .get("billingCycleEnd")
        .and_then(|v| v.as_str())
        .is_some();

    if has_billing_start && has_billing_end {
        let membership_type = data
            .get("membershipType")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        ValidateSessionResult {
            valid: true,
            membership_type,
            error: None,
        }
    } else {
        ValidateSessionResult {
            valid: false,
            membership_type: None,
            error: Some(t!("top.cursor.invalidResponseFormat").to_string()),
        }
    }
}

pub async fn fetch_cursor_usage_events_json(
    session_token: &str,
    timeout_override: Option<Duration>,
    sync_start: Option<i64>,
) -> Result<String> {
    fetch_cursor_usage_events_json_from(
        USAGE_EVENTS_JSON_ENDPOINT,
        session_token,
        timeout_override,
        CURSOR_MAX_JSON_BYTES,
        CURSOR_JSON_PAGE_SIZE,
        sync_start,
    )
    .await
}

/// Body of [`fetch_cursor_usage_events_json`] with the endpoint, byte ceiling,
/// and page size injected so tests can drive the real paginating path against a
/// local server.
///
/// Walks pages of `get-filtered-usage-events` (a POST endpoint carrying an
/// `Origin` header for its CSRF check) until it has collected every event, then
/// returns the dashboard response shape with all pages' `usageEventsDisplay`
/// aggregated into one array. `max_body_bytes` is a cumulative ceiling spanning
/// every page, and a page that omits the `usageEventsDisplay` array is an error
/// so a malformed 200 never masquerades as an empty result.
async fn fetch_cursor_usage_events_json_from(
    url: &str,
    session_token: &str,
    timeout_override: Option<Duration>,
    max_body_bytes: usize,
    page_size: usize,
    sync_start: Option<i64>,
) -> Result<String> {
    let client = build_cursor_http_client()?;
    let headers = build_cursor_json_headers(session_token);
    let mut all_events: Vec<serde_json::Value> = Vec::new();
    let mut total_count: Option<u64> = None;
    let remaining_bytes = Arc::new(AtomicUsize::new(max_body_bytes));

    // Send and read every page within the same wall-clock budget.
    let fetch_deadline = Instant::now() + timeout_override.unwrap_or(CURSOR_HTTP_TIMEOUT);
    let fetch_page = |page| {
        let remaining_bytes = Arc::clone(&remaining_bytes);
        let request = client
            .post(url)
            .headers(headers.clone())
            .json(&usage_events_request_body(page, page_size, sync_start));
        async move {
            let remaining_time = fetch_deadline.saturating_duration_since(Instant::now());
            if remaining_time.is_zero() {
                anyhow::bail!(t!("top.cursor.fetchBudgetExceeded"));
            }
            let response = request.timeout(remaining_time).send().await?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                anyhow::bail!(t!("top.cursor.sessionExpired"));
            }
            if !status.is_success() {
                anyhow::bail!(tr!("top.cursor.apiStatus", status = status));
            }
            if remaining_bytes.load(Ordering::Relaxed) == 0 {
                anyhow::bail!(tr!(
                    "top.cursor.jsonExceedsLimitAcrossPages",
                    max = max_body_bytes
                ));
            }
            let text = read_cursor_body_with_cap(
                response,
                &remaining_bytes,
                t!("top.cursor.labelUsageEventsJson"),
            )
            .await?;
            let mut page_value: serde_json::Value =
                serde_json::from_str(&text).context(t!("top.cursor.invalidUsageEventsJson"))?;
            let total = page_value
                .get("totalUsageEventsCount")
                .and_then(serde_json::Value::as_u64);
            // A malformed 200 must never masquerade as an empty page.
            let events = page_value
                .get_mut("usageEventsDisplay")
                .and_then(serde_json::Value::as_array_mut)
                .context(t!("top.cursor.missingUsageEventsArray"))?;
            Ok((total, std::mem::take(events)))
        }
    };

    let mut completed = false;
    let mut page = 1;
    while page <= CURSOR_MAX_JSON_PAGES {
        let (reported_total, events) = fetch_page(page).await?;
        total_count = total_count.or(reported_total);
        let received = events.len();
        all_events.extend(events);

        // A short page with a known total can mean the server clamped the
        // requested size. Keep that walk sequential so it never skips pages.
        let done = match total_count {
            Some(total) if all_events.len() as u64 >= total => true,
            Some(total) if received == 0 => {
                anyhow::bail!(tr!("top.cursor.emptyPageBeforeTotal", total = total));
            }
            Some(_) => false,
            None => received == 0 || received < page_size,
        };
        if done {
            completed = true;
            break;
        }

        if let Some(total) = total_count.filter(|_| page == 1 && received == page_size) {
            let total_pages = total.div_ceil(page_size as u64);
            if total_pages > CURSOR_MAX_JSON_PAGES as u64 {
                break;
            }
            let total_pages = total_pages as usize;
            let mut pages = 2..=total_pages;
            let mut ordered = vec![Vec::new(); total_pages - 1];
            let mut in_flight = JoinSet::new();
            loop {
                while in_flight.len() < CURSOR_JSON_CONCURRENCY {
                    let Some(number) = pages.next() else { break };
                    let fetch = fetch_page(number);
                    in_flight
                        .spawn(async move { Ok::<_, anyhow::Error>((number, fetch.await?.1)) });
                }
                // Observe failures in completion order. Returning drops the
                // JoinSet and aborts any outstanding requests.
                let Some(result) = in_flight.join_next().await else {
                    break;
                };
                let (number, events) = result??;
                if events.is_empty() {
                    anyhow::bail!(tr!("top.cursor.emptyPageBeforeTotal", total = total));
                }
                ordered[number - 2] = events;
            }
            all_events.extend(ordered.into_iter().flatten());
            if all_events.len() as u64 >= total {
                completed = true;
                break;
            }
            // If a later page was short, continue the usual walk to the total
            // (or the page cap) rather than publishing a partial history.
            page = total_pages;
        }
        page += 1;
    }

    // Exhausting the page cap without a clean stop means only part of the history
    // was collected; caching it would masquerade as a full sync, so fail instead.
    if !completed {
        anyhow::bail!(tr!(
            "top.cursor.pageLimitExceeded",
            max = CURSOR_MAX_JSON_PAGES
        ));
    }

    let aggregated = serde_json::json!({
        "totalUsageEventsCount": all_events.len(),
        "usageEventsDisplay": all_events,
    });
    serde_json::to_string(&aggregated).context(t!("top.cursor.serializeCacheFailed"))
}

/// Reads a Cursor response body, charging each chunk to a shared byte budget.
/// `Content-Length` allows early refusal, but a missing or understated header
/// cannot bypass the cap. Atomic subtraction keeps concurrent pages from
/// spending the same bytes; the counter does not synchronize other state.
///
/// `reqwest` is built here with `default-features = false`, so `bytes_stream()`
/// (feature `stream`) does not exist. `Response::chunk` is ungated and is the
/// same primitive `antigravity::read_reqwest_response_with_cap` uses for this
/// job. Decoding stays `from_utf8_lossy` because that is what `Response::text`
/// does without the `charset` feature — the bytes a valid export produces are
/// unchanged, and a malformed one still degrades the way it always did rather
/// than turning into a new error.
async fn read_cursor_body_with_cap(
    mut response: reqwest::Response,
    remaining_bytes: &AtomicUsize,
    label: &str,
) -> Result<String> {
    let max_body_bytes = remaining_bytes.load(Ordering::Relaxed);
    if let Some(advertised) = response.content_length() {
        if advertised > max_body_bytes as u64 {
            anyhow::bail!(tr!(
                "top.cursor.bodyAdvertisedTooLarge",
                label = label,
                size = advertised,
                max = max_body_bytes
            ));
        }
    }

    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| tr!("top.cursor.readBodyFailed", label = label))?
    {
        if let Err(remaining) =
            remaining_bytes.try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(chunk.len())
            })
        {
            anyhow::bail!(tr!(
                "top.cursor.bodyTooLarge",
                label = label,
                max = body.len() + remaining,
                read = body.len().saturating_add(chunk.len())
            ));
        }
        body.extend_from_slice(&chunk);
    }

    Ok(String::from_utf8_lossy(&body).into_owned())
}

async fn sync_cursor_cache_with_fetcher<F, Fut>(fetch_usage_json: F) -> SyncCursorResult
where
    F: Fn(String, Option<i64>, bool) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let home_dir = match home_dir() {
        Ok(home_dir) => home_dir,
        Err(e) => {
            return SyncCursorResult {
                synced: false,
                rows: 0,
                error: Some(tr!("top.cursor.homeDirFailed", error = e)),
            };
        }
    };

    sync_cursor_cache_with_fetcher_in_home(&home_dir, fetch_usage_json).await
}

async fn sync_cursor_cache_with_fetcher_in_home<F, Fut>(
    home_dir: &Path,
    fetch_usage_json: F,
) -> SyncCursorResult
where
    F: Fn(String, Option<i64>, bool) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    migrate_cache_dir_from_old_path_in_home(home_dir);

    let store = match load_credentials_store_from_home(home_dir) {
        Some(s) => s,
        None => {
            return SyncCursorResult {
                synced: false,
                rows: 0,
                error: Some(t!("top.cursor.notAuthenticated").to_string()),
            };
        }
    };

    if store.accounts.is_empty() {
        return SyncCursorResult {
            synced: false,
            rows: 0,
            error: Some(t!("top.cursor.notAuthenticated").to_string()),
        };
    }

    let cache_dir = cursor_cache_dir();
    if let Err(e) = fs::create_dir_all(&cache_dir) {
        return SyncCursorResult {
            synced: false,
            rows: 0,
            error: Some(tr!("top.cursor.createCacheDirFailed", error = e)),
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700));
    }

    let mut total_rows = 0;
    let mut success_count = 0;
    let mut errors: Vec<String> = Vec::new();

    for (account_id, credentials) in &store.accounts {
        let is_active = account_id == &store.active_account_id;

        let file_path = if is_active {
            cache_dir.join("usage.json")
        } else {
            cache_dir.join(format!(
                "usage.{}.json",
                sanitize_account_id_for_filename(account_id)
            ))
        };

        // Fetch only what the cache does not already cover. The full history
        // grows without bound and the implicit sync's budget does not, so a
        // download of everything is what eventually stops fitting (#90).
        let cached_json = fs::read_to_string(&file_path).ok();
        let cached_events = cached_usage_events(cached_json.as_deref());
        let sync_start = incremental_sync_start_ms(&cached_events);
        // Once an account's cache holds billing rows it is pinned to the
        // billing endpoint; the cache itself is the persisted pin.
        let pinned_to_billing = cached_events.iter().any(billing::is_billing_event);

        match fetch_usage_json(
            credentials.session_token.clone(),
            sync_start,
            pinned_to_billing,
        )
        .await
        {
            Ok(json_text) => {
                let fetched_events = cached_usage_events(Some(&json_text));
                let legacy_csv = file_path.with_extension("csv");

                // An incremental fetch returning nothing means no new usage in
                // the window, which is the ordinary case for an idle account —
                // not the suspicious empty result below. The cache already holds
                // the history, so leave it exactly as it is.
                if sync_start.is_some() && fetched_events.is_empty() {
                    total_rows += cached_events.len();
                    success_count += 1;
                    continue;
                }

                // A zero-event result is suspicious once cached history exists:
                // overwriting `usage.json` with nothing and archiving the legacy
                // CSV would strip real usage from reports. Keep both caches intact
                // and record it so the next sync can recover instead.
                if fetched_events.is_empty() && (file_path.exists() || legacy_csv.exists()) {
                    errors.push(format!(
                        "{}: sync returned zero events; keeping existing cache",
                        account_id
                    ));
                    continue;
                }

                // Incoming is authoritative for what it covers; everything older
                // than the window survives from the cache.
                let merged = merge_cursor_usage_events(cached_events, fetched_events);
                let event_count = merged.len();
                let json_text = match serde_json::to_string(&serde_json::json!({
                    "totalUsageEventsCount": event_count,
                    "usageEventsDisplay": merged,
                })) {
                    Ok(text) => text,
                    Err(e) => {
                        errors.push(format!("{}: {}", account_id, e));
                        continue;
                    }
                };

                if let Err(e) = atomic_write_file(&file_path, &json_text) {
                    errors.push(format!("{}: {}", account_id, e));
                } else {
                    total_rows += event_count;
                    success_count += 1;
                    // Archive (don't delete) the legacy CSV counterpart now that
                    // JSON is authoritative: pre-migration history survives and
                    // the scanner never parses both and double-counts this account.
                    if legacy_csv.exists() {
                        let label = legacy_csv
                            .file_stem()
                            .and_then(|stem| stem.to_str())
                            .unwrap_or("usage");
                        let _ = archive_cache_file_in_dir(&cache_dir, &legacy_csv, label);
                    }
                }
            }
            Err(e) => {
                errors.push(format!("{}: {}", account_id, e));
            }
        }
    }

    // Reconcile the active account's leftover per-account duplicate. The active
    // account is cached as `usage.json`; a `usage.<active_id>.json` copy left
    // over from when it was a secondary is only safe to drop once `usage.json`
    // actually exists on disk — whether this run just wrote it or a prior run
    // did. Gating on that existence keeps the duplicate when a failed first-time
    // fetch leaves no `usage.json` (it is then the only data we have), while a
    // failed fetch that still has a good `usage.json` clears the duplicate so the
    // scanner never reads both JSON caches and double-counts the active account.
    // The JSON dup is a stale copy (removed); the legacy CSV dup is archived so
    // pre-migration history survives.
    if cache_dir.join("usage.json").exists() {
        let active_sanitized = sanitize_account_id_for_filename(&store.active_account_id);
        let dup_json = cache_dir.join(format!("usage.{active_sanitized}.json"));
        if dup_json.exists() {
            let _ = fs::remove_file(&dup_json);
        }
        let dup_csv = cache_dir.join(format!("usage.{active_sanitized}.csv"));
        if dup_csv.exists() {
            let label = dup_csv
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("usage");
            let _ = archive_cache_file_in_dir(&cache_dir, &dup_csv, label);
        }
    }

    // Touch the sync-attempt marker unconditionally after the per-account loop
    // (regardless of partial failures). The marker's mtime short-circuits the
    // secondary-account freshness check so a permanently-stale secondary
    // doesn't force an implicit sync on every invocation. We ignore errors
    // here — if the marker can't be written (e.g. disk full) the gate simply
    // falls through to the cache-freshness check as before.
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(cache_dir.join(CURSOR_SYNC_ATTEMPT_MARKER));

    if success_count == 0 {
        return SyncCursorResult {
            synced: false,
            rows: 0,
            error: Some(
                errors
                    .first()
                    .cloned()
                    .unwrap_or_else(|| t!("top.cursor.syncFailedBail").to_string()),
            ),
        };
    }

    SyncCursorResult {
        synced: true,
        rows: total_rows,
        error: if errors.is_empty() {
            None
        } else {
            Some(tr!(
                "top.cursor.someAccountsFailed",
                done = errors.len(),
                total = store.accounts.len()
            ))
        },
    }
}

/// Timeout override for the usage download: explicit syncs get the longer
/// [`CURSOR_EXPLICIT_SYNC_TIMEOUT`]; implicit syncs keep the client default.
fn sync_timeout_override(explicit: bool) -> Option<Duration> {
    explicit.then_some(CURSOR_EXPLICIT_SYNC_TIMEOUT)
}

pub async fn sync_cursor_cache(explicit: bool) -> SyncCursorResult {
    // Only an explicit `tokens cursor sync` refreshes from the selected local
    // login (CLI or desktop). The implicit sync in `tokens submit` uses the
    // credentials stored by `tokens cursor login` and nothing else.
    if explicit {
        let _ = ensure_credentials_from_local_cursor();
    }

    sync_cursor_cache_with_fetcher(
        move |session_token, sync_start, pinned_to_billing| async move {
            let budget = sync_timeout_override(explicit).unwrap_or(CURSOR_HTTP_TIMEOUT);
            fetch_account_usage(
                pinned_to_billing,
                sync_start,
                async {
                    tokio::time::timeout(
                        budget,
                        billing::fetch(&session_token, Some(budget), sync_start),
                    )
                    .await
                    .context("Cursor billing sync timed out")?
                },
                || async {
                    tokio::time::timeout(
                        budget,
                        fetch_cursor_usage_events_json(&session_token, Some(budget), sync_start),
                    )
                    .await
                    .context("Cursor usage sync timed out")?
                },
            )
            .await
        },
    )
    .await
}

/// Choose between the billing and legacy usage endpoints for one account.
///
/// The two endpoints report the same usage under different event IDs, so an
/// account must never alternate between them. Once its cache holds billing rows
/// (`pinned_to_billing`) only billing is used, and a billing failure fails this
/// sync, keeping the cache as it is, rather than falling back to legacy. An
/// account that has never returned billing rows keeps using legacy.
///
/// A new cache that billing bootstraps also takes the legacy history, for usage
/// older than anything billing returned. The merge keeps only the legacy rows
/// that precede the billing rows (see `billing::reconcile_legacy`), and a legacy
/// failure there leaves the billing history alone.
async fn fetch_account_usage<B, L, LFut>(
    pinned_to_billing: bool,
    sync_start: Option<i64>,
    billing: B,
    legacy: L,
) -> Result<String>
where
    B: std::future::Future<Output = Result<String>>,
    L: FnOnce() -> LFut,
    LFut: std::future::Future<Output = Result<String>>,
{
    let billing = billing.await;
    if pinned_to_billing {
        return billing.context("Cursor billing request failed; legacy usage is not used for an account already synced from billing");
    }
    match billing {
        Ok(json) => {
            let billing_events = cached_usage_events(Some(&json));
            if billing_events.is_empty() {
                return legacy().await;
            }
            if sync_start.is_some() {
                return Ok(json);
            }
            let mut events = billing_events;
            if let Ok(legacy_json) = legacy().await {
                events.extend(cached_usage_events(Some(&legacy_json)));
            }
            Ok(serde_json::json!({ "usageEventsDisplay": events }).to_string())
        }
        Err(billing_error) => legacy().await.map_err(|legacy_error| {
            anyhow::anyhow!(
                "Cursor billing request failed: {billing_error:#}; legacy request failed: {legacy_error:#}"
            )
        }),
    }
}

fn archive_cache_file(file_path: &std::path::Path, label: &str) -> Result<()> {
    let cache_dir = get_cursor_cache_dir()?;
    archive_cache_file_in_dir(&cache_dir, file_path, label)
}

/// Moves `file_path` into `<cache_dir>/archive/` under a timestamped, sanitized
/// name so a legacy cache is preserved rather than deleted during migration.
///
/// Kept `cache_dir`-relative (rather than resolving the real cache dir itself)
/// so callers inside a synced-home flow archive into the same directory they are
/// operating on and tests can point it at a temporary home.
fn archive_cache_file_in_dir(
    cache_dir: &std::path::Path,
    file_path: &std::path::Path,
    label: &str,
) -> Result<()> {
    let archive_dir = cache_dir.join("archive");
    if !archive_dir.exists() {
        fs::create_dir_all(&archive_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&archive_dir, fs::Permissions::from_mode(0o700))?;
        }
    }

    let safe_label = sanitize_account_id_for_filename(label);
    let ts = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S").to_string();
    let ext = file_path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("csv");
    let dest = archive_dir.join(format!("{}-{}.{}", safe_label, ts, ext));
    fs::rename(file_path, dest)?;
    Ok(())
}

pub fn run_cursor_login(name: Option<String>, source: LocalAuthSource) -> Result<()> {
    use colored::Colorize;
    use tokio::runtime::Runtime;

    let rt = Runtime::new()?;

    println!("\n  {}\n", t!("top.cursor.loginTitle").cyan());

    if let Some(ref label) = name {
        if find_account(label).is_some() {
            println!(
                "  {}",
                tr!("top.cursor.accountExists", label = label).yellow()
            );
            println!();
            return Ok(());
        }
    }

    println!("{}", t!("top.cursor.checkingLocalLogin").bright_black());
    let token = match read_local_cursor_session_token(source) {
        Ok(token) => {
            if let Some(user_id) = extract_user_id_from_session_token(&token) {
                println!(
                    "{}",
                    tr!("top.cursor.foundLocalSessionWithId", user_id = user_id).bright_black()
                );
            } else {
                println!("{}", t!("top.cursor.foundLocalSession").bright_black());
            }
            token
        }
        Err(local_err) => {
            if source != LocalAuthSource::Auto {
                return Err(local_err);
            }
            println!(
                "{}",
                tr!("top.cursor.localLoginUnavailable", error = local_err).bright_black()
            );
            print!("{}", t!("top.cursor.enterSessionToken"));
            std::io::stdout().flush()?;
            let pasted = rpassword::read_password().context(t!("top.cursor.readSessionToken"))?;
            let pasted = pasted.trim().to_string();
            if pasted.is_empty() {
                println!("\n  {}\n", t!("top.cursor.noTokenProvided").yellow());
                return Ok(());
            }
            pasted
        }
    };

    println!();
    println!("{}", t!("top.cursor.validatingToken").bright_black());

    let result = rt.block_on(async { validate_cursor_session(&token).await });

    if !result.valid {
        let msg = result
            .error
            .unwrap_or_else(|| t!("top.cursor.invalidSessionToken").to_string());
        println!(
            "\n  {}\n",
            tr!("top.cursor.checkAndRetry", error = msg).red()
        );
        std::process::exit(1);
    }

    let account_id = save_credentials(&token, name.as_deref())?;
    let mut store = load_credentials_store().context("Cursor credentials were not saved")?;
    store.local_auth_source = source;
    save_credentials_store(&store)?;

    let display_name = name.as_deref().unwrap_or(&account_id);
    println!(
        "\n  {}",
        tr!("top.cursor.loggedInAs", account = display_name.bold()).green()
    );
    println!(
        "{}",
        tr!("top.cursor.accountId", id = account_id).bright_black()
    );
    println!();

    Ok(())
}

pub fn run_cursor_logout(name: Option<String>, all: bool, purge_cache: bool) -> Result<()> {
    use colored::Colorize;

    if all {
        let accounts = list_accounts();
        if accounts.is_empty() {
            println!("\n  {}\n", t!("top.cursor.noAccounts").yellow());
            return Ok(());
        }

        remove_all_accounts(purge_cache)?;
        println!("\n  {}\n", t!("top.cursor.loggedOutAll").green());
        return Ok(());
    }

    if let Some(ref account_name) = name {
        remove_account(account_name, purge_cache)?;
        println!(
            "\n  {}\n",
            tr!("top.cursor.loggedOutAccount", account = account_name).green()
        );
        return Ok(());
    }

    let Some(store) = load_credentials_store() else {
        println!("\n  {}\n", t!("top.cursor.noAccounts").yellow());
        return Ok(());
    };
    let active_id = store.active_account_id.clone();
    let display = store
        .accounts
        .get(&active_id)
        .and_then(|a| a.label.clone())
        .unwrap_or_else(|| active_id.clone());

    remove_account(&active_id, purge_cache)?;
    println!(
        "\n  {}\n",
        tr!("top.cursor.loggedOutAccount", account = display).green()
    );

    Ok(())
}

pub fn run_cursor_status(name: Option<String>) -> Result<()> {
    use colored::Colorize;
    use tokio::runtime::Runtime;

    let rt = Runtime::new()?;

    let credentials = if let Some(ref account_name) = name {
        load_credentials_for(account_name)
    } else {
        load_active_credentials()
    };

    let credentials = match credentials {
        Some(c) => c,
        None => {
            if let Some(ref account_name) = name {
                println!(
                    "\n  {}\n",
                    tr!("top.cursor.accountNotFound", name = account_name).red()
                );
            } else {
                println!("\n  {}", t!("top.cursor.noAccounts").yellow());
                println!("{}", t!("top.cursor.loginHint").bright_black());
            }
            return Ok(());
        }
    };

    println!("\n  {}\n", t!("top.cursor.statusTitle").cyan());

    let display_name = credentials
        .label
        .as_deref()
        .unwrap_or(t!("top.cursor.noLabel"));
    println!(
        "{}",
        tr!("top.cursor.account", account = display_name).white()
    );
    if let Some(ref uid) = credentials.user_id {
        println!("{}", tr!("top.cursor.userId", id = uid).bright_black());
    }

    println!("{}", t!("top.cursor.validatingSession").bright_black());

    let result = rt.block_on(async { validate_cursor_session(&credentials.session_token).await });

    if result.valid {
        println!("  {}", t!("top.cursor.sessionValid").green());
        if let Some(membership) = result.membership_type {
            println!(
                "{}",
                tr!("top.cursor.membership", kind = membership).bright_black()
            );
        }
    } else {
        let msg = result
            .error
            .unwrap_or_else(|| t!("top.cursor.invalidOrExpired").to_string());
        println!("  {}", tr!("top.cursor.sessionStatus", status = msg).red());
    }
    println!();

    Ok(())
}

pub fn run_cursor_accounts(json: bool) -> Result<()> {
    use colored::Colorize;

    let accounts = list_accounts();

    if json {
        #[derive(Serialize)]
        struct Output {
            accounts: Vec<AccountInfo>,
        }
        let output = Output { accounts };
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if accounts.is_empty() {
        println!("\n  {}\n", t!("top.cursor.noAccounts").yellow());
        return Ok(());
    }

    println!("{}", t!("top.cursor.accountsTitle").cyan());
    for acct in &accounts {
        let name = if let Some(ref label) = acct.label {
            format!("{} ({})", label, acct.id)
        } else {
            acct.id.clone()
        };
        let marker = if acct.is_active { "*" } else { "-" };
        let marker_colored = if acct.is_active {
            marker.green().to_string()
        } else {
            marker.bright_black().to_string()
        };
        println!("  {} {}", marker_colored, name);
    }
    println!();

    Ok(())
}

pub fn run_cursor_sync(json: bool) -> Result<()> {
    use colored::Colorize;
    use tokio::runtime::Runtime;

    let rt = Runtime::new()?;
    let result = rt.block_on(sync_cursor_cache(true));

    // A failed sync must exit non-zero so `tokens cursor sync && ...` stops,
    // and the human-readable failure belongs on stderr so `--json` stdout stays
    // parseable. The JSON payload itself is still written to stdout first.
    // A failed sync must exit non-zero so `tokens cursor sync && ...` stops.
    // The `--json` branch keeps stdout to the payload alone; the human-readable
    // diagnostic goes to stderr, and the bail is terse so it does not repeat it.
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        if !result.synced {
            anyhow::bail!(t!("top.cursor.syncFailedBail"));
        }
        return Ok(());
    }

    println!("\n  {}\n", t!("top.cursor.syncTitle").cyan());
    if result.synced {
        println!("{}", tr!("top.cursor.synced", count = result.rows).green());
        if let Some(error) = result.error {
            eprintln!("{}", tr!("top.cursor.warning", error = error).yellow());
        }
        println!();
        return Ok(());
    }

    match result.error {
        Some(error) => eprintln!(
            "{}\n",
            tr!("top.cursor.syncFailedWith", error = error).red()
        ),
        None => eprintln!("{}\n", t!("top.cursor.syncFailed").red()),
    }

    anyhow::bail!(t!("top.cursor.syncFailedBail"));
}

pub fn run_cursor_switch(name: &str) -> Result<()> {
    use colored::Colorize;

    set_active_account(name)?;
    println!(
        "\n  {}\n",
        tr!("top.cursor.switched", account = name.bold()).green()
    );

    Ok(())
}

#[cfg(test)]
mod local_auth_tests {
    use super::*;

    #[test]
    fn cli_selection_never_reads_desktop_credentials() {
        assert_eq!(
            read_local_session_with(
                LocalAuthSource::Cli,
                || Ok("cli".into()),
                || panic!("must not read IDE")
            )
            .unwrap(),
            "cli"
        );
        assert!(read_local_session_with(
            LocalAuthSource::Cli,
            || anyhow::bail!("not logged in"),
            || panic!("must not fall back to IDE")
        )
        .is_err());
    }

    #[test]
    fn auto_supports_cli_only_installs_and_preserves_desktop_precedence() {
        assert_eq!(
            read_local_session_with(
                LocalAuthSource::Auto,
                || Ok("cli".into()),
                || anyhow::bail!("no IDE")
            )
            .unwrap(),
            "cli"
        );
        assert_eq!(
            read_local_session_with(
                LocalAuthSource::Auto,
                || panic!("desktop already found"),
                || Ok("desktop".into())
            )
            .unwrap(),
            "desktop"
        );
    }

    #[test]
    fn old_credentials_default_to_auto_and_cli_preference_survives_serialization() {
        let mut store: CursorCredentialsStore = serde_json::from_value(
            serde_json::json!({"version":1,"activeAccountId":"fixture","accounts":{}}),
        )
        .unwrap();
        assert_eq!(store.local_auth_source, LocalAuthSource::Auto);
        store.local_auth_source = LocalAuthSource::Cli;
        let saved = serde_json::to_value(store).unwrap();
        assert_eq!(saved["localAuthSource"], "cli");
        assert_eq!(
            serde_json::from_value::<CursorCredentialsStore>(saved)
                .unwrap()
                .local_auth_source,
            LocalAuthSource::Cli
        );
    }
}

#[cfg(test)]
mod usage_source_tests {
    use super::*;

    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Runtime::new().unwrap().block_on(future)
    }

    fn usage(events: &[serde_json::Value]) -> Result<String> {
        Ok(serde_json::json!({ "usageEventsDisplay": events }).to_string())
    }

    fn row(id: &str, ts: i64, model: &str, input: i64) -> serde_json::Value {
        serde_json::json!({
            "usageEventId": id,
            "timestamp": ts.to_string(),
            "model": model,
            "tokenUsage": {"inputTokens": input, "outputTokens": 10},
        })
    }

    fn total_input(events: &[serde_json::Value]) -> i64 {
        events
            .iter()
            .map(|event| event["tokenUsage"]["inputTokens"].as_i64().unwrap())
            .sum()
    }

    async fn no_legacy() -> Result<String> {
        panic!("a billing account must not read the legacy endpoint")
    }

    #[test]
    fn a_billing_account_never_falls_back_to_legacy() {
        let failed = run(fetch_account_usage(
            true,
            Some(1),
            async { anyhow::bail!("billing unavailable") },
            no_legacy,
        ));
        assert!(failed.is_err(), "the sync is skipped, the cache kept");

        let idle = run(fetch_account_usage(
            true,
            Some(1),
            async { usage(&[]) },
            no_legacy,
        ))
        .unwrap();
        assert!(cached_usage_events(Some(&idle)).is_empty());
    }

    #[test]
    fn an_account_never_on_billing_keeps_using_legacy() {
        let legacy = row("legacy", 1_000, "gpt-5", 5);
        let from_empty = run(fetch_account_usage(
            false,
            Some(1),
            async { usage(&[]) },
            || async { usage(std::slice::from_ref(&legacy)) },
        ))
        .unwrap();
        assert_eq!(cached_usage_events(Some(&from_empty)), vec![legacy.clone()]);

        let from_error = run(fetch_account_usage(
            false,
            Some(1),
            async { anyhow::bail!("billing unavailable") },
            || async { usage(std::slice::from_ref(&legacy)) },
        ))
        .unwrap();
        assert_eq!(cached_usage_events(Some(&from_error)), vec![legacy]);
    }

    /// Sync 1 bootstraps from billing (plus the legacy history that precedes
    /// it); sync 2 hits a build or a code path that still asks legacy and gets
    /// the same usage under other ids and another model name. The cache must
    /// still count each event once.
    #[test]
    fn an_endpoint_flip_across_syncs_does_not_double_count() {
        let day = 86_400_000;
        let t = 1_800_000_000_000;
        let old = row("legacy-old", t - 30 * day, "claude-4.5-sonnet", 100);
        let billing = vec![
            row("billing:a", t, "claude-4.5-sonnet", 1_000),
            row("billing:b", t + day, "composer-2", 2_000),
        ];
        let legacy_twins = vec![
            row("legacy-a", t - 1_500, "claude-4.5-sonnet-thinking", 1_000),
            row("legacy-b", t + day, "default", 2_000),
        ];

        let bootstrap = run(fetch_account_usage(
            false,
            None,
            async { usage(&billing) },
            || async {
                let mut history = vec![old.clone()];
                history.extend(legacy_twins.clone());
                usage(&history)
            },
        ))
        .unwrap();
        let cache = merge_cursor_usage_events(Vec::new(), cached_usage_events(Some(&bootstrap)));
        assert_eq!(total_input(&cache), 3_100);
        assert!(cache.iter().any(billing::is_billing_event));

        let cache = merge_cursor_usage_events(cache, legacy_twins.clone());
        assert_eq!(
            total_input(&cache),
            3_100,
            "legacy twins were counted again"
        );

        // And the other direction: a legacy cache that later moves to billing.
        let legacy_cache = merge_cursor_usage_events(Vec::new(), {
            let mut history = vec![old];
            history.extend(legacy_twins);
            history
        });
        let cache = merge_cursor_usage_events(legacy_cache, billing);
        assert_eq!(total_input(&cache), 3_100);
    }
}

#[cfg(test)]
mod mock_http {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    pub(super) async fn bind() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/usage", listener.local_addr().unwrap());
        (listener, url)
    }

    pub(super) async fn request(listener: &TcpListener) -> (TcpStream, String, Vec<u8>) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut request_line = String::new();
        assert!(stream.read_line(&mut request_line).await.unwrap() > 0);
        let mut length = 0;
        loop {
            let mut header = String::new();
            assert!(stream.read_line(&mut header).await.unwrap() > 0);
            if header == "\r\n" {
                break;
            }
            let (name, value) = header.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        (stream.into_inner(), request_line, body)
    }

    pub(super) async fn respond(mut stream: TcpStream, status: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }
}

#[cfg(test)]
mod usage_pagination_tests {
    use super::{mock_http::*, *};
    use serde_json::{json, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const TEST_BUDGET: Duration = Duration::from_secs(5);

    async fn page_request(listener: &TcpListener, page_size: usize) -> (usize, TcpStream) {
        let (socket, line, bytes) = request(listener).await;
        assert_eq!(line, "POST /usage HTTP/1.1\r\n");
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let page = body["page"].as_u64().unwrap() as usize;
        assert_eq!(
            body,
            json!({"teamId": 0, "page": page, "pageSize": page_size})
        );
        (page, socket)
    }

    fn page_body(events: &[usize], total: usize) -> String {
        json!({"usageEventsDisplay": events, "totalUsageEventsCount": total}).to_string()
    }

    async fn fetch(url: &str, page_size: usize, cap: usize) -> Result<String> {
        fetch_cursor_usage_events_json_from(url, "fixture", Some(TEST_BUDGET), cap, page_size, None)
            .await
    }

    #[tokio::test]
    async fn concurrent_pages_are_reassembled_in_request_order() {
        let (listener, url) = bind().await;
        let server = tokio::spawn(async move {
            let (page, first) = page_request(&listener, 1).await;
            assert_eq!(page, 1);
            respond(first, "200 OK", &page_body(&[1], 6)).await;

            // Withhold all responses until four requests overlap. Page 6 is
            // only served after page 3, while page 2 is still outstanding.
            let mut pending = std::collections::BTreeMap::new();
            for _ in 0..4 {
                let (page, socket) = page_request(&listener, 1).await;
                assert!(pending.insert(page, socket).is_none());
            }
            assert_eq!(pending.keys().copied().collect::<Vec<_>>(), [2, 3, 4, 5]);
            respond(pending.remove(&3).unwrap(), "200 OK", &page_body(&[3], 6)).await;
            let (page, sixth) = page_request(&listener, 1).await;
            assert_eq!(page, 6);
            respond(sixth, "200 OK", &page_body(&[6], 6)).await;
            for (page, socket) in pending.into_iter().rev() {
                respond(socket, "200 OK", &page_body(&[page], 6)).await;
            }
        });
        let text = fetch(&url, 1, 4096).await.unwrap();
        assert_eq!(
            cached_usage_events(Some(&text)),
            (1..=6).map(|n| json!(n)).collect::<Vec<_>>()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn concurrent_bodies_share_one_byte_cap_even_without_content_length() {
        let (listener, url) = bind().await;
        let body_bytes = page_body(&[1], 3).len();
        let cap = 3 * body_bytes - 1;
        let server = tokio::spawn(async move {
            let (_, first) = page_request(&listener, 1).await;
            respond(first, "200 OK", &page_body(&[1], 3)).await;
            let first_pending = page_request(&listener, 1).await;
            let second_pending = page_request(&listener, 1).await;
            for (page, mut socket) in [first_pending, second_pending] {
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                    page_body(&[page], 3)
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let error = fetch(&url, 1, cap).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            tr!(
                "top.cursor.bodyTooLarge",
                label = t!("top.cursor.labelUsageEventsJson"),
                max = body_bytes - 1,
                read = body_bytes
            )
        );
        server.await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn later_page_error_cancels_an_earlier_inflight_page() {
        for (status, expected) in [
            (
                "500 Internal Server Error",
                tr!(
                    "top.cursor.apiStatus",
                    status = reqwest::StatusCode::INTERNAL_SERVER_ERROR
                ),
            ),
            ("200 OK", tr!("top.cursor.emptyPageBeforeTotal", total = 3)),
        ] {
            let (listener, url) = bind().await;
            let server = tokio::spawn(async move {
                let (_, first) = page_request(&listener, 1).await;
                respond(first, "200 OK", &page_body(&[1], 3)).await;
                let a = page_request(&listener, 1).await;
                let b = page_request(&listener, 1).await;
                let ((2, held), (3, failing)) = (if a.0 == 2 { (a, b) } else { (b, a) }) else {
                    panic!("expected pages 2 and 3");
                };
                respond(failing, status, &page_body(&[], 3)).await;
                held
            });
            let error = fetch(&url, 1, 4096).await.unwrap_err();
            assert_eq!(error.to_string(), expected);
            let mut held = server.await.unwrap();
            let read = tokio::time::timeout(TEST_BUDGET, held.read(&mut [0])).await;
            assert_eq!(read.unwrap().unwrap(), 0, "page 2 was not cancelled");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rejects_a_total_beyond_the_page_limit_without_requesting_page_two() {
        let (listener, url) = bind().await;
        let serve = async {
            let (page, socket) = page_request(&listener, 1).await;
            assert_eq!(page, 1);
            respond(
                socket,
                "200 OK",
                &page_body(&[1], CURSOR_MAX_JSON_PAGES + 1),
            )
            .await;
            let (unexpected, _) = page_request(&listener, 1).await;
            panic!("unexpected page {unexpected} after an over-limit total");
        };
        let error = tokio::select! {
            result = fetch(&url, 1, 4096) => result.unwrap_err(),
            () = serve => unreachable!(),
        };
        assert_eq!(
            error.to_string(),
            tr!("top.cursor.pageLimitExceeded", max = CURSOR_MAX_JSON_PAGES)
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_expired_budget_does_not_start_a_request() {
        let (listener, url) = bind().await;
        let error = tokio::select! {
            result = fetch_cursor_usage_events_json_from(&url, "fixture", Some(Duration::ZERO), 4096, 1, None) => result.unwrap_err(),
            _ = listener.accept() => panic!("request started after the fetch deadline"),
        };
        assert_eq!(error.to_string(), t!("top.cursor.fetchBudgetExceeded"));
    }

    #[tokio::test]
    async fn clamped_pages_and_pages_without_a_total_keep_the_sequential_walk() {
        for clamped in [true, false] {
            let (listener, url) = bind().await;
            let page_size = if clamped { 3 } else { 2 };
            let server = tokio::spawn(async move {
                for (page, events) in [(1, &[1, 2][..]), (2, &[3, 4][..]), (3, &[5][..])] {
                    let (requested, socket) = page_request(&listener, page_size).await;
                    assert_eq!(requested, page);
                    let body = if clamped {
                        page_body(events, 5)
                    } else {
                        json!({"usageEventsDisplay": events}).to_string()
                    };
                    respond(socket, "200 OK", &body).await;
                }
            });
            let text = fetch(&url, page_size, 4096).await.unwrap();
            assert_eq!(
                cached_usage_events(Some(&text)),
                (1..=5).map(|n| json!(n)).collect::<Vec<_>>()
            );
            server.await.unwrap();
        }
    }
}

#[cfg(test)]
mod incremental_sync_tests {
    use super::*;

    fn event(id: Option<&str>, ts: &str, tokens: i64) -> serde_json::Value {
        let mut value = serde_json::json!({
            "timestamp": ts,
            "model": "gpt-5.5",
            "conversationId": "conv-1",
            "tokenUsage": {
                "inputTokens": tokens,
                "outputTokens": 1,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0,
            },
        });
        if let Some(id) = id {
            value["usageEventId"] = serde_json::json!(id);
        }
        value
    }

    fn ids(events: &[serde_json::Value]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                event
                    .get("usageEventId")
                    .and_then(|id| id.as_str())
                    .unwrap_or("-")
                    .to_string()
            })
            .collect()
    }

    /// The property the whole design rests on: an incremental fetch covers only
    /// recent history, so everything older has to survive from the cache. A
    /// merge that dropped those rows would silently delete real usage, and
    /// unlike a kept duplicate nothing downstream could recover it.
    #[test]
    fn merge_keeps_cached_events_the_incoming_window_does_not_cover() {
        let cached = vec![
            event(Some("old-1"), "1000", 10),
            event(Some("old-2"), "2000", 20),
            event(Some("recent"), "9000", 30),
        ];
        let incoming = vec![
            event(Some("recent"), "9000", 55),
            event(Some("new"), "9500", 7),
        ];

        let merged = merge_cursor_usage_events(cached, incoming);
        assert_eq!(ids(&merged), vec!["old-1", "old-2", "recent", "new"]);
        // The refetched snapshot is authoritative for the event it covers.
        assert_eq!(merged[2]["tokenUsage"]["inputTokens"], 55);
    }

    /// A re-fetched snapshot replaces its cached predecessor rather than being
    /// stored beside it — keying on the event id is what makes that possible.
    #[test]
    fn merge_replaces_a_snapshot_instead_of_accumulating_it() {
        let cached = vec![event(Some("e1"), "1000", 10)];
        let incoming = vec![event(Some("e1"), "1000", 99)];

        let merged = merge_cursor_usage_events(cached, incoming);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["tokenUsage"]["inputTokens"], 99);
    }

    /// Duplicates already sitting in a cache written before snapshot collapse
    /// must not be multiplied by the replacement.
    #[test]
    fn merge_collapses_cached_duplicates_of_one_event() {
        let cached = vec![
            event(Some("e1"), "1000", 10),
            event(Some("e1"), "1000", 20),
            event(Some("e1"), "1000", 30),
        ];
        let incoming = vec![event(Some("e1"), "1000", 44)];

        let merged = merge_cursor_usage_events(cached, incoming);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["tokenUsage"]["inputTokens"], 44);
    }

    /// Without an id a row is keyed on its projection, so an identical row is
    /// recognized while a row differing in tokens stays separate.
    #[test]
    fn merge_keys_id_less_rows_on_their_projection() {
        let cached = vec![event(None, "1000", 10), event(None, "1000", 20)];
        let incoming = vec![event(None, "1000", 10)];

        let merged = merge_cursor_usage_events(cached, incoming);
        assert_eq!(merged.len(), 2, "the differing row is not merged away");
    }

    /// A cold cache has nothing to merge, and the fetch is the whole history.
    #[test]
    fn merge_on_an_empty_cache_is_the_incoming_history() {
        let incoming = vec![event(Some("a"), "1", 1), event(Some("b"), "2", 2)];
        assert_eq!(merge_cursor_usage_events(Vec::new(), incoming).len(), 2);
    }

    #[test]
    fn watermark_reads_both_string_and_numeric_timestamps() {
        let events = vec![
            event(Some("a"), "1000", 1),
            serde_json::json!({"timestamp": 5000, "model": "m"}),
            event(Some("c"), "3000", 1),
        ];
        assert_eq!(usage_events_watermark_ms(&events), Some(5000));
    }

    #[test]
    fn watermark_ignores_rows_without_a_usable_timestamp() {
        let events = vec![
            serde_json::json!({"model": "m"}),
            serde_json::json!({"timestamp": "not-a-number", "model": "m"}),
            serde_json::json!({"timestamp": 0, "model": "m"}),
            event(Some("a"), "700", 1),
        ];
        assert_eq!(usage_events_watermark_ms(&events), Some(700));
    }

    #[test]
    fn sync_start_backs_off_by_the_correction_window_and_clock_slack() {
        let watermark = 10_000_000_000_i64;
        let cached = vec![event(Some("a"), &watermark.to_string(), 1)];
        assert_eq!(
            incremental_sync_start_ms(&cached),
            Some(watermark - CURSOR_USAGE_CORRECTION_WINDOW_MS - CURSOR_USAGE_CLOCK_SKEW_MS)
        );
    }

    /// Never negative, and an empty or unusable cache asks for everything.
    #[test]
    fn sync_start_is_absent_without_a_usable_cache() {
        assert_eq!(incremental_sync_start_ms(&[]), None);
        assert_eq!(
            incremental_sync_start_ms(&[serde_json::json!({"model": "m"})]),
            None
        );
        let early = vec![event(Some("a"), "5", 1)];
        assert_eq!(incremental_sync_start_ms(&early), Some(0));
    }

    #[test]
    fn cached_events_treats_malformed_or_absent_json_as_empty() {
        assert!(cached_usage_events(None).is_empty());
        assert!(cached_usage_events(Some("not json")).is_empty());
        assert!(cached_usage_events(Some("{}")).is_empty());
        assert_eq!(
            cached_usage_events(Some(r#"{"usageEventsDisplay":[{"model":"m"}]}"#)).len(),
            1
        );
    }

    #[test]
    fn request_body_sends_a_date_bound_only_when_syncing_incrementally() {
        let full = usage_events_request_body(1, CURSOR_JSON_PAGE_SIZE, None);
        assert!(full.get("startDate").is_none());
        assert_eq!(full["pageSize"], 1000);

        let incremental = usage_events_request_body(2, 500, Some(1_700_000_000_000));
        assert_eq!(incremental["startDate"], 1_700_000_000_000_i64);
        assert_eq!(incremental["pageSize"], 500);
        assert_eq!(incremental["page"], 2);
    }

    /// The identity is the event id when there is one, so two snapshots of one
    /// event collide while two different events never do.
    #[test]
    fn identity_prefers_the_event_id_over_the_projection() {
        let a = event(Some("e1"), "1000", 10);
        let b = event(Some("e1"), "1000", 999);
        let c = event(Some("e2"), "1000", 10);
        assert_eq!(
            cursor_usage_event_identity(&a),
            cursor_usage_event_identity(&b)
        );
        assert_ne!(
            cursor_usage_event_identity(&a),
            cursor_usage_event_identity(&c)
        );
    }

    #[test]
    fn identity_ignores_a_blank_event_id() {
        let blank = serde_json::json!({
            "usageEventId": "   ", "timestamp": "1000", "model": "m",
            "conversationId": "c", "tokenUsage": {"inputTokens": 1},
        });
        assert!(cursor_usage_event_identity(&blank).starts_with("row:"));
    }
}

#[cfg(test)]
mod session_subject_tests {
    use super::{cursor_user_id_from_sub, session_token_from_access_token, workos_session_cookie};
    use base64::Engine;

    fn jwt(sub: &str) -> String {
        let payload = serde_json::json!({"sub": sub}).to_string();
        format!(
            "header.{}.signature",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
        )
    }

    #[test]
    fn github_numeric_subject_is_kept_whole() {
        let token = jwt("github|12345678");
        let session = session_token_from_access_token(&token).unwrap();
        assert_eq!(session, format!("github|12345678%3A%3A{token}"));
        assert_eq!(
            workos_session_cookie(&session),
            format!("WorkosCursorSessionToken=github%7C12345678%3A%3A{token}")
        );
    }

    #[test]
    fn workos_subject_still_collapses_to_the_user_id() {
        assert_eq!(
            cursor_user_id_from_sub("auth0|user_abc").as_deref(),
            Some("user_abc")
        );
        assert_eq!(
            cursor_user_id_from_sub("github|user_01ABC").as_deref(),
            Some("user_01ABC")
        );
        assert_eq!(
            cursor_user_id_from_sub("user_abc").as_deref(),
            Some("user_abc")
        );
    }

    #[test]
    fn unsafe_or_empty_subjects_stay_unparseable() {
        assert_eq!(cursor_user_id_from_sub("github|12345678;evil"), None);
        assert_eq!(cursor_user_id_from_sub("github|id\r\nInjected"), None);
        assert_eq!(cursor_user_id_from_sub("github|"), None);
        assert_eq!(cursor_user_id_from_sub("a|b|c"), None);
        assert!(session_token_from_access_token(&jwt("github|12345678;evil")).is_err());
    }
}
