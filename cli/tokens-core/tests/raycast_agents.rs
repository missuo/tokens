mod common;

use rusqlite::Connection;
use std::fs;
use tokens_core::scanner::{scan_all_clients_with_scanner_settings, ScannerSettings};
use tokens_core::{
    parse_local_unified_messages_with_pricing_uncached, ClientId, LocalParseOptions,
};

#[tokio::test]
async fn raycast_agents_preserves_per_cursor_deltas_and_reads_live_wal() {
    let home = common::temp_home();
    let root = home
        .path()
        .join("Library/Application Support/com.raycast.agents");
    fs::create_dir_all(&root).unwrap();
    let db = Connection::open(root.join("agents.db")).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE ai_token_usage (
            run_id TEXT, cursor INTEGER, occurred_at INTEGER, session_id TEXT, model_id TEXT,
            uncached_input INTEGER, cache_read INTEGER, cache_write INTEGER, output INTEGER,
            PRIMARY KEY(run_id, cursor)
         );
         INSERT INTO ai_token_usage VALUES
            ('r', 1, 1797615849306, 's', 'local-subscription/codex/gpt-5', 10, 80, 0, 5),
            ('r', 2, 1797615849307, 's', 'local-subscription/codex/gpt-5', 10, 80, 0, 5),
            ('b', 1, 1797615849308, NULL, 'claude-sonnet-4', 2, 3, 4, 1),
            ('c', 1, 1797615849309, NULL, NULL, 0, 0, 0, 0),
            ('d', 1, 1797615849310, NULL, NULL, -1, 3, 0, 1);",
    )
    .unwrap();
    assert!(ClientId::RaycastAgents.submit_default());
    let options = LocalParseOptions {
        home_dir: Some(home.path().to_string_lossy().into_owned()),
        use_env_roots: false,
        clients: Some(vec!["raycast-agents".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    };
    let mut rows = parse_local_unified_messages_with_pricing_uncached(options, None)
        .await
        .unwrap();
    rows.sort_by_key(|row| row.timestamp);
    assert_eq!(rows.len(), 3);
    let first = &rows[0];
    assert_eq!(first.client, "raycast-agents");
    assert_eq!(first.timestamp, 1797615849306);
    assert_eq!(first.model_id, "gpt-5");
    assert_eq!(first.provider_id, "openai");
    assert_eq!(first.tokens.input, 10);
    assert_eq!(first.tokens.cache_read, 80);
    assert_eq!(first.tokens.total(), 95);
    assert_ne!(first.dedup_key, rows[1].dedup_key);
    assert_eq!(rows[2].session_id, "raycast-agents:b");
    assert_eq!(rows[2].tokens.cache_write, 4);
    assert_eq!(rows[2].tokens.total(), 10);
}

#[test]
fn raycast_agents_excludes_embedded_logs_even_on_provider_only_scans() {
    let home = common::temp_home();
    let embedded = home
        .path()
        .join("Library/Application Support/com.raycast.agents/ai/provider-sessions");
    let external = home.path().join("external");
    for path in [&embedded, &external] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("rollout-test.jsonl"), "{}").unwrap();
    }
    for id in [ClientId::Codex, ClientId::Claude] {
        let mut settings = ScannerSettings::default();
        settings.extra_scan_paths.insert(
            id.as_str().to_string(),
            vec![embedded.clone(), external.clone()],
        );
        let scan = scan_all_clients_with_scanner_settings(
            home.path().to_str().unwrap(),
            &[id.as_str().to_string()],
            false,
            &settings,
        );
        assert_eq!(scan.get(id), &[external.join("rollout-test.jsonl")]);
    }
}
