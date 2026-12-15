//! The archive has no session, timestamp, device, pricing or submission fields.
//! Send only day aggregates and (for Claude) independently verified window sums.

use super::{parse_calendar_date, parse_ccusage, parse_export, ImportOutcome};
use crate::{auth, settings, t, timezone};
use anyhow::{bail, ensure, Context, Result};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokens_core::{ClientId, LocalParseOptions, TokenBreakdown, UnifiedMessage};

mod claude;

const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Archive<'a> {
    origin: &'a str,
    scanned_from: NaiveDate,
    days: Vec<Day>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    window_totals: BTreeMap<String, BTreeMap<String, Cache>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Cache {
    cache_read: i64,
    cache_write: i64,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Usage {
    tokens: i64,
    cost: f64,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
}

#[derive(Serialize, Default)]
struct Client {
    #[serde(flatten)]
    usage: Usage,
    models: BTreeMap<String, Usage>,
}

#[derive(Serialize)]
struct Day {
    date: NaiveDate,
    tokens: i64,
    cost: f64,
    input: i64,
    output: i64,
    clients: BTreeMap<String, Client>,
}

impl Day {
    fn new(date: NaiveDate) -> Self {
        Self {
            date,
            tokens: 0,
            cost: 0.,
            input: 0,
            output: 0,
            clients: BTreeMap::new(),
        }
    }

    fn add(&mut self, client: String, model: &str, row: Usage) -> Result<()> {
        let model = tokens_core::canonical_model_id(model);
        ensure!(
            !client.trim().is_empty() && client.encode_utf16().count() <= 64,
            "Invalid client ID"
        );
        ensure!(
            !model.trim().is_empty() && model.encode_utf16().count() <= 200,
            "Invalid model ID"
        );
        ensure!(
            (0..=MAX_SAFE_INTEGER - self.tokens).contains(&row.tokens),
            "Unsafe token count on {}",
            self.date
        );
        self.tokens += row.tokens;
        self.cost += row.cost;
        ensure!(self.cost.is_finite(), "Invalid cost on {}", self.date);
        self.input += row.input;
        self.output += row.output;
        let entry = self.clients.entry(client).or_default();
        for total in [&mut entry.usage, entry.models.entry(model).or_default()] {
            total.tokens += row.tokens;
            total.cost += row.cost;
            total.input += row.input;
            total.output += row.output;
            total.cache_read += row.cache_read;
            total.cache_write += row.cache_write;
            total.reasoning += row.reasoning;
        }
        ensure!(
            self.clients.len() <= 64,
            "Too many clients on {}",
            self.date
        );
        Ok(())
    }
}

pub fn claude_cache_path() -> Result<String> {
    let home = tokens_core::get_home_dir_string(&None).map_err(anyhow::Error::msg)?;
    let root = ClientId::Claude.data().root.resolve(&home);
    Ok(Path::new(&root)
        .join("stats-cache.json")
        .display()
        .to_string())
}

// Same roots, dedup and pinned date bucketing as submit, without price lookups,
// remote sync, or touching the persistent parse cache or timezone settings.
fn scan(clients: Option<Vec<String>>) -> Result<Vec<UnifiedMessage>> {
    let options = LocalParseOptions {
        use_env_roots: true,
        clients,
        scanner_settings: settings::load_scanner_settings(),
        ..Default::default()
    };
    tokio::runtime::Runtime::new()?
        .block_on(tokens_core::parse_local_unified_messages_with_pricing_uncached(options, None))
        .map_err(anyhow::Error::msg)
}

fn aggregate<'a>(
    origin: &'a str,
    outcome: ImportOutcome,
    cutoff: NaiveDate,
) -> Result<Archive<'a>> {
    ensure!(outcome.multi_model_fallback_rows == 0, "Missing per-model breakdown for multiple models; refusing to assign totals to the first model");
    ensure!(
        outcome.negative_values_clamped == 0
            && outcome.unparseable_cost_rows == 0
            && outcome.non_finite_cost_rows == 0
            && outcome.suspect_cost_rows == 0,
        "Malformed counts or costs; inspect the export with import --dry-run"
    );
    if let Some(warning) = outcome.breakdown_reconciliation_warnings.first() {
        bail!("Inconsistent aggregate: {warning}");
    }
    let mut days = Vec::new();
    for source in outcome.graph.contributions {
        let date = parse_calendar_date(&source.date)?;
        ensure!(
            date < cutoff,
            "{date} overlaps the scanned range starting {cutoff}; export only earlier days"
        );
        let mut day = Day::new(date);
        for row in source.clients {
            let TokenBreakdown {
                input,
                output,
                cache_read,
                cache_write,
                reasoning,
            } = row.tokens;
            day.add(
                row.client,
                &row.model_id,
                Usage {
                    tokens: row.tokens.total(),
                    cost: row.cost,
                    input,
                    output,
                    cache_read,
                    cache_write,
                    reasoning,
                },
            )?;
        }
        days.push(day);
    }
    Ok(Archive {
        origin,
        scanned_from: cutoff,
        days,
        window_totals: BTreeMap::new(),
    })
}

fn cutoff(explicit: Option<&str>, messages: &[UnifiedMessage]) -> Result<NaiveDate> {
    let earliest = messages
        .iter()
        .map(|m| m.date.as_str())
        .min()
        .map(parse_calendar_date)
        .transpose()?;
    let requested = explicit.map(parse_calendar_date).transpose()?;
    let date = requested
        .or(earliest)
        .context("No surviving local usage; provide a verified --scanned-from YYYY-MM-DD")?;
    if let Some(first) = earliest {
        ensure!(
            date <= first,
            "Cutoff {date} would overlap local usage starting {first}"
        );
    }
    ensure!(
        date <= timezone::current().today(),
        "Archive cutoff cannot be in the future"
    );
    Ok(date)
}

pub fn run(
    origin: &str,
    contents: &str,
    scanned_from: Option<&str>,
    output: Option<String>,
    dry_run: bool,
    upload: bool,
) -> Result<()> {
    let archive = if origin == "claude-stats-cache" {
        ensure!(
            scanned_from.is_none(),
            "Claude stats-cache requires an automatic cutoff"
        );
        let messages = scan(Some(vec!["claude".into()]))?;
        claude::reconstruct(contents, &messages)?
    } else {
        let outcome = if origin == "ccusage" {
            parse_ccusage(contents, false)?
        } else {
            parse_export(origin, contents)?
        };
        let clients = if outcome.unknown_clients.is_empty() {
            Some(outcome.graph.summary.clients.clone())
        } else {
            eprintln!(
                "Unrecognized or unspecified clients: {}. Checking all local clients for overlap.",
                outcome.unknown_clients.join(", ")
            );
            None
        };
        aggregate(origin, outcome, cutoff(scanned_from, &scan(clients)?)?)?
    };
    let days = &archive.days;
    ensure!(
        (1..=4000).contains(&days.len()),
        "Archive requires 1–4000 historical days"
    );
    let tokens: i128 = days.iter().map(|d| i128::from(d.tokens)).sum();
    eprintln!(
        "Unranked archive: {origin}, {} day(s) ({} to {}), {tokens} tokens in daily rows; scanned from {}.",
        days.len(),
        days[0].date,
        days[days.len() - 1].date,
        archive.scanned_from
    );
    if origin == "claude-stats-cache" {
        let cache: i128 = archive
            .window_totals
            .values()
            .flat_map(|m| m.values())
            .map(|c| i128::from(c.cache_read) + i128::from(c.cache_write))
            .sum();
        eprintln!("Daily tokens are input + output only (split and cost unknown). Verified cache tokens included separately for the whole window: {cache}.");
    }
    eprintln!("Uploading replaces the entire {origin} archive, not scanned usage.");
    if dry_run {
        eprintln!("Dry run: no upload or file written.");
    } else if upload {
        tokio::runtime::Runtime::new()?.block_on(send(&archive))?;
    } else {
        let json = serde_json::to_string_pretty(&archive)?;
        if let Some(path) = output {
            std::fs::write(path, json)?;
        } else {
            println!("{json}");
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Receipt {
    success: bool,
    ranked: bool,
    origin: String,
    days: usize,
}

async fn send(archive: &Archive<'_>) -> Result<()> {
    let token = auth::resolve_api_token().context(t!("cli.submit.loginOrEnv"))?;
    let response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(10))
        .build()?
        .post(format!(
            "{}/api/archive",
            auth::get_api_base_url().trim_end_matches('/')
        ))
        .bearer_auth(token.token)
        .json(archive)
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        let body = response
            .json::<serde_json::Value>()
            .await
            .unwrap_or_default();
        bail!(
            "Archive upload failed ({status}): {} {}",
            body["error"].as_str().unwrap_or_default(),
            body["detail"].as_str().unwrap_or_default()
        );
    }
    let receipt: Receipt = response
        .json()
        .await
        .context("Missing archive confirmation")?;
    ensure!(
        receipt.success
            && !receipt.ranked
            && receipt.origin == archive.origin
            && receipt.days == archive.days.len(),
        "Server did not confirm the unranked archive"
    );
    eprintln!("Archived {} days. Not ranked.", receipt.days);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    const STATS: &str = r#"{
        "dailyModelTokens": [
            {"date":"2025-01-02", "tokensByModel":{"sonnet":5}},
            {"date":"2025-01-01", "tokensByModel":{"sonnet":17}}
        ],
        "lastComputedDate":"2025-01-02",
        "modelUsage":{"sonnet":{"inputTokens":10,"outputTokens":12,
            "cacheReadInputTokens":150,"cacheCreationInputTokens":25}}
    }"#;

    fn transcript(date: &str) -> UnifiedMessage {
        let mut msg = UnifiedMessage::new(
            "claude",
            "sonnet",
            "anthropic",
            "private",
            0,
            TokenBreakdown {
                input: 2,
                output: 3,
                cache_read: 50,
                cache_write: 5,
                reasoning: 0,
            },
            1.,
        );
        msg.date = date.into();
        msg
    }

    #[test]
    fn stats_cache_reconciles_through_snapshot_without_inventing_a_split() {
        let messages = [transcript("2025-01-03"), transcript("2025-01-02")];
        let payload = to_value(claude::reconstruct(STATS, &messages).unwrap()).unwrap();
        assert_eq!(payload["scannedFrom"], "2025-01-02");
        assert_eq!(payload["origin"], "claude-stats-cache");
        assert_eq!(payload["days"].as_array().unwrap().len(), 1);
        let day = &payload["days"][0];
        assert_eq!(day["date"], "2025-01-01");
        assert_eq!(day["tokens"], 17);
        assert_eq!(
            day["clients"]["claude"]["models"]["sonnet"],
            json!({
                "tokens":17, "input":0, "output":0, "cacheRead":0, "cacheWrite":0, "reasoning":0, "cost":0.0
            })
        );
        assert_eq!(
            payload["windowTotals"],
            json!({"claude":{"sonnet":{"cacheRead":100,"cacheWrite":20}}})
        );
        assert!(!payload.to_string().contains("private"));
        assert!(day.get("timestamp").is_none());
    }

    #[test]
    fn missing_cache_is_not_a_zero_lifetime_claim() {
        let stats = STATS.replace("\"cacheReadInputTokens\":150,", "");
        let payload = claude::reconstruct(&stats, &[transcript("2025-01-02")]).unwrap();
        assert!(to_value(payload).unwrap().get("windowTotals").is_none());
    }

    #[test]
    fn refuses_unverified_history_even_when_lifetime_totals_match() {
        assert!(claude::reconstruct(STATS, &[]).is_err());
        for bad in [
            STATS.replace(":5}", ":4}").replace(":17}", ":18}"),
            STATS.replace(":10,", ":11,"),
            STATS.replace(":150,", ":49,"),
            STATS.replace("2025-01-01", "2025-01-02"),
        ] {
            assert!(claude::reconstruct(&bad, &[transcript("2025-01-02")]).is_err());
        }
    }

    #[test]
    fn manual_cutoff_cannot_expand_local_window() {
        let messages = [transcript("2025-01-02")];
        assert!(cutoff(None, &[]).is_err());
        assert!(cutoff(Some("2025-01-03"), &messages).is_err());
        assert!(cutoff(Some("2025-01-01"), &messages).is_ok());
        assert!(cutoff(Some("2025-02-29"), &[]).is_err());
        assert!(cutoff(Some("2099-01-01"), &[]).is_err());
    }

    #[test]
    fn aggregate_rejects_boundary_and_keeps_reported_cache_daily() {
        let json = r#"{"dailyAggregates":[{"date":"2025-01-01","source":"zcode",
            "inputTokens":12,"cacheReadTokens":32,"totalCost":"1.25","modelsUsed":["m"]}]}"#;
        let build = |date| {
            aggregate(
                "clawdboard",
                parse_export("clawdboard", json).unwrap(),
                parse_calendar_date(date).unwrap(),
            )
        };
        assert!(build("2025-01-01").is_err());
        let payload = to_value(build("2025-01-02").unwrap()).unwrap();
        assert!(payload.get("windowTotals").is_none());
        let client = &payload["days"][0]["clients"]["zcode"];
        assert_eq!(client["tokens"], 44);
        assert_eq!(client["cost"], 1.25);
        assert_eq!(client["models"]["m"]["cacheRead"], 32);
    }

    #[test]
    fn ccusage_archive_does_not_guess_client_or_double_count_reasoning() {
        let json = r#"{"daily":[{"period":"2025-01-01","modelsUsed":["gpt-5"],"outputTokens":30,"reasoningOutputTokens":5}]}"#;
        let data = parse_ccusage(json, false).unwrap();
        let archive =
            aggregate("ccusage", data, parse_calendar_date("2025-01-02").unwrap()).unwrap();
        let client = &archive.days[0].clients["unknown"].usage;
        assert_eq!(
            (client.tokens, client.output, client.reasoning),
            (30, 25, 5)
        );
    }
}
