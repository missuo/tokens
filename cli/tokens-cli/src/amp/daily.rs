use super::{get_amp_cache_dir, run_amp, unexpected_output, LIST_TIMEOUT};
use anyhow::{Context, Result};
use chrono::{Local, NaiveDate, TimeZone, Utc};
use std::collections::BTreeMap;
use std::path::Path;
use tokens_core::{sessions::amp::DailyUsage, BucketTimezone, TokenBreakdown};

pub(super) fn sync(amp: &Path, days: u16, force: bool) -> Result<()> {
    let zone = crate::timezone::current();
    let today = zone.today();
    let dir = get_amp_cache_dir().join("daily");
    let now = Utc::now();
    for offset in 0..days {
        let date = today - chrono::Days::new(offset.into());
        let start = midnight(&zone, date)?;
        let end = midnight(&zone, date + chrono::Days::new(1))?;
        let path = dir.join(format!("{date}.json"));
        // Account and thread usage share 60 calls/hour. Resume a backfill
        // after a rate limit without fetching completed days again.
        let cutoff = match offset {
            0 => now - chrono::Duration::minutes(5),
            1 => end.max(now - chrono::Duration::hours(1)),
            _ => end,
        };
        if !force
            && std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<DailyUsage>(&bytes).ok())
                .is_some_and(|previous| {
                    previous.start == start.timestamp_millis()
                        && previous.end == end.timestamp_millis()
                        && previous.fetched >= cutoff.timestamp_millis()
                })
        {
            continue;
        }
        let args = [
            "usage",
            "--details",
            "--start",
            &start.to_rfc3339(),
            "--end",
            &end.to_rfc3339(),
        ];
        let output = run_amp(amp, &args, LIST_TIMEOUT)?;
        let models = parse_report(std::str::from_utf8(&output)?)
            .with_context(|| unexpected_output(&args))?;
        let usage = DailyUsage {
            start: start.timestamp_millis(),
            end: end.timestamp_millis(),
            fetched: now.timestamp_millis(),
            models,
        };
        crate::commands::usage::helpers::atomic_write_secret(&path, &serde_json::to_vec(&usage)?)?;
    }
    Ok(())
}

fn midnight(zone: &BucketTimezone, date: NaiveDate) -> Result<chrono::DateTime<Utc>> {
    let local = date.and_hms_opt(0, 0, 0).unwrap();
    match zone {
        BucketTimezone::Local => Local
            .from_local_datetime(&local)
            .earliest()
            .map(|t| t.to_utc()),
        BucketTimezone::Pinned(tz) => tz
            .from_local_datetime(&local)
            .earliest()
            .map(|t| t.to_utc()),
    }
    .with_context(|| format!("Invalid Amp day boundary: {date}"))
}

// Only consume the account total and the Models table. Later tables contain
// private thread titles and repeat the same usage under different groupings.
fn parse_report(report: &str) -> Option<BTreeMap<String, TokenBreakdown>> {
    let number = |s: &str| {
        s.trim()
            .replace(',', "")
            .parse::<i64>()
            .ok()
            .filter(|n| *n >= 0)
    };
    let mut lines = report.lines().map(str::trim);
    let total = number(lines.find_map(|line| line.strip_prefix("Total tokens:"))?)?;
    let mut models = BTreeMap::new();
    if total == 0 {
        return Some(models);
    }
    lines.find(|line| *line == "## Models")?;
    let mut table = lines
        .take_while(|line| !line.starts_with('#'))
        .filter(|line| line.starts_with('|'));
    let header = table
        .next()?
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect::<Vec<_>>();
    if !header.starts_with(&[
        "Model",
        "Uncached input",
        "Cache read",
        "Cache write",
        "Output",
        "Tokens",
    ]) {
        return None;
    }
    table.next()?;
    let mut sum = 0i64;
    for row in table {
        let mut cells = row.trim_matches('|').split('|').map(str::trim);
        let name = cells.next()?.trim_matches('`');
        if name.is_empty() {
            return None;
        }
        let tokens = TokenBreakdown {
            input: number(cells.next()?)?,
            cache_read: number(cells.next()?)?,
            cache_write: number(cells.next()?)?,
            output: number(cells.next()?)?,
            reasoning: 0,
        };
        if tokens.total() != number(cells.next()?)? {
            return None;
        }
        sum = sum.checked_add(tokens.total())?;
        *models.entry(name.to_owned()).or_default() += &tokens;
    }
    (sum == total).then_some(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_both_totals_and_ignores_thread_tables() {
        let report = "Total tokens: 1,010\n## Models\n\nSorted by recorded cost.\n\n| Model | Uncached input | Cache read | Cache write | Output | Tokens | Recorded cost |\n| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n| Opus 5.6 | 2 | 1,000 | 3 | 4 | 1,009 | $0.00 |\n| GPT-6.3 Astra | 0 | 0 | 0 | 1 | 1 | $0.00 |\n## Usage by Thread\n| private title | 1,010 |";
        let rows = parse_report(report).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows["Opus 5.6"],
            TokenBreakdown {
                input: 2,
                cache_read: 1000,
                cache_write: 3,
                output: 4,
                reasoning: 0
            }
        );
        for bad in [
            report.replace("1,010", "1,011"),
            report.replace("1,009", "1,008"),
            report.replace("Cache read", "Other"),
        ] {
            assert!(parse_report(&bad).is_none());
        }
        assert!(parse_report("Total tokens: 0").unwrap().is_empty());
    }

    #[test]
    fn account_window_follows_pinned_day_across_dst() {
        let zone = BucketTimezone::from_pinned_name(Some("America/New_York"));
        let date = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
        assert_eq!(
            (midnight(&zone, date.succ_opt().unwrap()).unwrap() - midnight(&zone, date).unwrap())
                .num_hours(),
            23
        );
    }
}
