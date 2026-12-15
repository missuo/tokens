use super::{cutoff, parse_calendar_date, Archive, Cache, Day, Usage, MAX_SAFE_INTEGER};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use tokens_core::{TokenBreakdown, UnifiedMessage};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
    daily_model_tokens: Vec<Daily>,
    model_usage: BTreeMap<String, Lifetime>,
    last_computed_date: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Daily {
    date: String,
    tokens_by_model: BTreeMap<String, i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lifetime {
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
}

pub(super) fn reconstruct(json: &str, messages: &[UnifiedMessage]) -> Result<Archive<'static>> {
    let stats: Stats = serde_json::from_str(json).context("Invalid Claude stats-cache")?;
    ensure!(
        !messages.is_empty(),
        "Cannot verify the cutoff without surviving Claude usage"
    );
    let scanned_from = cutoff(None, messages)?;
    let through = stats
        .last_computed_date
        .as_deref()
        .map(parse_calendar_date)
        .transpose()?;
    ensure!(
        through.is_none_or(|end| end >= scanned_from),
        "Stats cache predates the surviving transcripts; refresh it to verify overlap"
    );

    // Match every day/model still represented on both sides. Ignore sessions
    // newer than the snapshot, not unexplained differences within it.
    let mut scanned = BTreeMap::new();
    let mut overlap = BTreeMap::new();
    for message in messages {
        let date = parse_calendar_date(&message.date)?;
        if through.is_some_and(|end| date > end) {
            continue;
        }
        let tokens = &message.tokens;
        ensure!(
            message.client == "claude"
                && !message.model_attribution_conflicted
                && [
                    tokens.input,
                    tokens.output,
                    tokens.cache_read,
                    tokens.cache_write
                ]
                .iter()
                .all(|n| (0..=MAX_SAFE_INTEGER).contains(n)),
            "Invalid Claude transcript usage"
        );
        if tokens.total() == 0 {
            continue;
        }
        let model = message.model_id.as_str();
        *scanned.entry(model).or_insert_with(TokenBreakdown::default) += tokens;
        *overlap.entry((date, model.to_owned())).or_insert(0i128) +=
            i128::from(tokens.input + tokens.output);
    }
    ensure!(
        !overlap.is_empty(),
        "No transcript usage to verify against stats-cache"
    );

    let mut days = Vec::new();
    let mut seen = BTreeSet::new();
    let mut historical = BTreeMap::new();
    for row in stats.daily_model_tokens {
        let date = parse_calendar_date(&row.date)?;
        ensure!(seen.insert(date), "Duplicate stats-cache date {date}");
        ensure!(
            through.is_none_or(|end| date <= end),
            "Stats-cache date {date} after lastComputedDate"
        );
        let mut day = Day::new(date);
        for (model, tokens) in row.tokens_by_model {
            ensure!(
                (0..=MAX_SAFE_INTEGER).contains(&tokens),
                "Invalid count on {date}"
            );
            if tokens == 0 {
                continue;
            }
            ensure!(
                stats.model_usage.contains_key(&model),
                "Missing modelUsage for {model}"
            );
            if date >= scanned_from {
                ensure!(
                    overlap.remove(&(date, model.clone())) == Some(i128::from(tokens)),
                    "Claude usage differs from stats-cache for {model} on {date}"
                );
            } else {
                *historical.entry(model.clone()).or_insert(0i128) += i128::from(tokens);
                // Only the combined count is known. The API requires zero
                // placeholders for the unknown split and price.
                day.add(
                    "claude".into(),
                    &model,
                    Usage {
                        tokens,
                        ..Default::default()
                    },
                )?;
            }
        }
        if day.tokens > 0 {
            days.push(day);
        }
    }
    ensure!(
        overlap.is_empty(),
        "Surviving Claude usage is missing from stats-cache"
    );
    ensure!(
        !days.is_empty(),
        "No historical Claude usage before {scanned_from}"
    );
    days.sort_by_key(|d| d.date);

    let mut cache = BTreeMap::new();
    for (model, lifetime) in stats.model_usage {
        let live = scanned.remove(model.as_str()).unwrap_or_default();
        let historical_tokens = historical.get(&model).copied().unwrap_or_default();
        let input = lifetime.input_tokens;
        let output = lifetime.output_tokens;
        ensure!(
            (live.input..=MAX_SAFE_INTEGER).contains(&input)
                && (live.output..=MAX_SAFE_INTEGER).contains(&output)
                && i128::from(input - live.input + output - live.output) == historical_tokens,
            "Claude lifetime input + output does not reconcile for {model}"
        );
        let (Some(read), Some(write)) = (
            lifetime.cache_read_input_tokens,
            lifetime.cache_creation_input_tokens,
        ) else {
            if historical_tokens > 0 {
                eprintln!("Missing lifetime cache counts for {model}; omitting its cache totals.");
            }
            continue;
        };
        ensure!(
            (live.cache_read..=MAX_SAFE_INTEGER).contains(&read)
                && (live.cache_write..=MAX_SAFE_INTEGER).contains(&write),
            "Claude cache totals do not reconcile for {model}"
        );
        let cache_read = read - live.cache_read;
        let cache_write = write - live.cache_write;
        if cache_read > 0 || cache_write > 0 {
            ensure!(
                historical_tokens > 0,
                "No historical window for {model} cache totals"
            );
            let totals = cache
                .entry(tokens_core::canonical_model_id(&model))
                .or_insert(Cache {
                    cache_read: 0,
                    cache_write: 0,
                });
            totals.cache_read += cache_read;
            totals.cache_write += cache_write;
            ensure!(
                totals.cache_read <= MAX_SAFE_INTEGER && totals.cache_write <= MAX_SAFE_INTEGER,
                "Unsafe cache count for {model}"
            );
        }
    }
    let mut window_totals = BTreeMap::new();
    if !cache.is_empty() {
        window_totals.insert("claude".into(), cache);
    }
    Ok(Archive {
        origin: "claude-stats-cache",
        scanned_from,
        days,
        window_totals,
    })
}
