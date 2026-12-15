//! Mistral Vibe and vibe-acp share a unified journal. A generation's manifest
//! timestamps the journal segment by path, not by generation number.

use super::utils::{
    for_each_json_line, parse_timestamp_str, read_file_or_none, split_inclusive_usage,
};
use super::{normalize_workspace_key, workspace_label_from_key, UnifiedMessage};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// The cache and parser must see exactly the same set of rotating files.
pub(crate) fn vibe_related_paths(meta: &Path) -> Vec<(String, PathBuf)> {
    let Some(root) = meta.parent() else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for (dir, depth) in [("generations", 2), ("journal", 1)] {
        for entry in WalkDir::new(root.join(dir))
            .follow_root_links(false)
            .min_depth(depth)
            .max_depth(depth)
            .into_iter()
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let matches = if dir == "journal" {
                path.extension().is_some_and(|ext| ext == "jsonl")
            } else {
                entry.file_name() == "manifest.json"
            };
            if !matches {
                continue;
            }
            if let Ok(relative) = path.strip_prefix(root) {
                let key = relative.to_string_lossy().replace('\\', "/");
                files.push((key, entry.into_path()));
            }
        }
    }
    files.sort_unstable();
    files
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&read_file_or_none(path)?).ok()
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub fn parse_vibe_session(path: &Path) -> Vec<UnifiedMessage> {
    let Some(meta) = read_json(path) else {
        return Vec::new();
    };
    let Some(session) = text(&meta["session_id"]).or_else(|| path.parent()?.file_name()?.to_str())
    else {
        return Vec::new();
    };
    let active = text(&meta["config"]["active_model"]);
    let model = text(&meta["config"]["model_name"])
        .or(active)
        .unwrap_or("unknown");
    let provider = active.unwrap_or("mistral");
    let workspace = text(&meta["origin_directory"]).and_then(normalize_workspace_key);
    let fallback = ["start_time", "end_time"]
        .into_iter()
        .find_map(|key| text(&meta[key]).and_then(parse_timestamp_str));

    let files = vibe_related_paths(path);
    let mut timestamps = HashMap::new();
    for (_, manifest) in files
        .iter()
        .filter(|(key, _)| key.starts_with("generations/"))
    {
        let Some(data) = read_json(manifest) else {
            continue;
        };
        // Match against discovered files only; never open a path from the manifest.
        if let (Some(segment), Some(time)) = (
            text(&data["recovery_journal_segment"]["path"]),
            text(&data["created_at"]).and_then(parse_timestamp_str),
        ) {
            timestamps.insert(segment.replace('\\', "/"), time);
        }
    }

    let mut messages = Vec::new();
    let mut seen = HashSet::new();
    for (key, journal) in files
        .into_iter()
        .filter(|(key, _)| key.starts_with("journal/"))
    {
        let Some(timestamp) = timestamps.get(&key).copied().or(fallback) else {
            continue;
        };
        for_each_json_line(&journal, &mut |_, line| {
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                return;
            };
            // The following core_input echoes the same usage with a different hash.
            if record["type"] != "action_result" {
                return;
            }
            let usage = &record["payload"]["result"]["result"]["usage"];
            let count = |key: &str| usage[key].as_i64().unwrap_or_default();
            let tokens = split_inclusive_usage(
                count("input_tokens"),
                count("cached_input_tokens"),
                count("cache_write_tokens"),
                count("output_tokens"),
                count("reasoning_tokens"),
            );
            if tokens.total() == 0 {
                return;
            }
            let dedup_key =
                text(&record["record_sha256"]).map(|hash| format!("vibe:{session}:{hash}"));
            if dedup_key
                .as_ref()
                .is_some_and(|id| !seen.insert(id.clone()))
            {
                return;
            }
            let mut message = UnifiedMessage::new_with_dedup(
                "vibe", model, provider, session, timestamp, tokens, 0.0, dedup_key,
            );
            message.set_workspace(
                workspace.clone(),
                workspace.as_deref().and_then(workspace_label_from_key),
            );
            messages.push(message);
        });
    }
    messages
}
