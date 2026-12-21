mod common;

use rusqlite::Connection;
use serial_test::serial;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use tokens_core::scanner::{scan_all_clients_with_scanner_settings, ScannerSettings};
use tokens_core::{
    parse_local_unified_messages_with_pricing, parse_local_unified_messages_with_pricing_uncached,
    ClientId, LocalParseOptions, PathRoot,
};

fn seed_alma_db(db_path: &Path) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE providers (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            type TEXT NOT NULL
        );
        CREATE TABLE workspaces (
            id TEXT PRIMARY KEY,
            path TEXT NOT NULL,
            name TEXT NOT NULL
        );
        CREATE TABLE chat_threads (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace_id TEXT
        );
        CREATE TABLE usage_records (
            id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            thread_id TEXT NOT NULL,
            model TEXT,
            provider_id TEXT,
            date TEXT NOT NULL,
            input_tokens INTEGER DEFAULT 0,
            output_tokens INTEGER DEFAULT 0,
            cached_input_tokens INTEGER DEFAULT 0,
            cache_write_input_tokens INTEGER DEFAULT 0,
            reasoning_tokens INTEGER DEFAULT 0,
            total_tokens INTEGER DEFAULT 0,
            timestamp TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE aux_usage_records (
            id TEXT PRIMARY KEY,
            purpose TEXT NOT NULL,
            model TEXT,
            provider_id TEXT,
            thread_id TEXT,
            date TEXT NOT NULL,
            input_tokens INTEGER DEFAULT 0,
            output_tokens INTEGER DEFAULT 0,
            cached_input_tokens INTEGER DEFAULT 0,
            cache_write_input_tokens INTEGER DEFAULT 0,
            reasoning_tokens INTEGER DEFAULT 0,
            total_tokens INTEGER DEFAULT 0,
            timestamp TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        INSERT INTO providers (id, name, type) VALUES
            ('anthropic-main', 'Anthropic', 'anthropic'),
            ('magpie', 'Magpie', 'custom');
        INSERT INTO workspaces (id, path, name) VALUES
            ('ws-1', '/repos/alma-demo', 'alma-demo');
        INSERT INTO chat_threads (id, title, workspace_id) VALUES
            ('thr-1', 'Implement parser', 'ws-1');
        INSERT INTO usage_records
            (id, message_id, thread_id, model, provider_id, date, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens, total_tokens, timestamp, created_at)
        VALUES
            ('u-1', 'm-1', 'thr-1', 'anthropic-main:claude-sonnet-4-5', 'anthropic-main', '2026-12-20', 5000, 400, 3500, 500, 120, 5400, '2026-12-20T09:00:00.000Z', '2026-12-20T09:00:01.000Z');
        INSERT INTO aux_usage_records
            (id, purpose, model, provider_id, thread_id, date, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens, total_tokens, timestamp, created_at)
        VALUES
            ('a-1', 'subagent', 'magpie:remote-magpie/auto/deepseek-v4.1-flash', 'magpie', 'thr-1', '2026-12-20', 1200, 200, 900, 0, 80, 1400, '2026-12-20T09:02:00.000Z', '2026-12-20T09:02:00.000Z'),
            ('a-2', 'tool', 'magpie:auto/deepseek-v4.1-flash', 'magpie', '', '2026-12-20', 300, 60, 0, 0, 20, 360, '2026-12-20T09:03:00.000Z', '2026-12-20T09:03:00.000Z');
        "#,
    )
    .unwrap();
}

#[tokio::test]
async fn alma_parses_default_app_data_db_and_dedupes_extra_scan_paths() {
    let home = common::temp_home();
    let app_data = PathBuf::from(
        PathRoot::AppData.resolve_with_env_strategy(home.path().to_str().unwrap(), false),
    );
    let db_path = app_data.join("alma").join("chat_threads.db");
    seed_alma_db(&db_path);

    // Also copy the exact same database into an extra scan path to verify
    // message-level dedup prevents double-counting overlapping backups/mirrors.
    let mirror_dir = home.path().join("extra-alma");
    let mirror_db = mirror_dir.join("chat_threads.db");
    seed_alma_db(&mirror_db);

    let mut extra_scan_paths = BTreeMap::new();
    extra_scan_paths.insert("alma".to_string(), vec![mirror_dir]);

    assert!(ClientId::Alma.submit_default());
    let options = LocalParseOptions {
        home_dir: Some(home.path().to_string_lossy().into_owned()),
        use_env_roots: false,
        clients: Some(vec!["alma".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings {
            extra_scan_paths,
            ..ScannerSettings::default()
        },
    };

    let mut messages = parse_local_unified_messages_with_pricing_uncached(options, None)
        .await
        .unwrap();
    messages.sort_by_key(|m| m.timestamp);

    assert_eq!(
        messages.len(),
        3,
        "expected 1 primary + 2 aux rows without double counting mirrored DB"
    );

    let main = &messages[0];
    assert_eq!(main.client, "alma");
    assert_eq!(main.model_id, "claude-sonnet-4-5");
    assert_eq!(main.provider_id, "anthropic");
    assert_eq!(main.session_id, "thr-1");
    assert_eq!(main.session_title.as_deref(), Some("Implement parser"));
    assert_eq!(main.workspace_label.as_deref(), Some("alma-demo"));
    assert_eq!(main.tokens.input, 1000);
    assert_eq!(main.tokens.cache_read, 3500);
    assert_eq!(main.tokens.cache_write, 500);
    assert_eq!(main.tokens.output, 280);
    assert_eq!(main.tokens.reasoning, 120);
    assert_eq!(main.tokens.total(), 5400);

    let subagent = &messages[1];
    assert_eq!(subagent.model_id, "remote-magpie/auto/deepseek-v4.1-flash");
    assert_eq!(subagent.provider_id, "magpie");
    assert_eq!(subagent.session_id, "thr-1");
    assert_eq!(subagent.agent.as_deref(), Some("aux:subagent"));
    assert_eq!(subagent.tokens.input, 300);
    assert_eq!(subagent.tokens.cache_read, 900);
    assert_eq!(subagent.tokens.output, 120);
    assert_eq!(subagent.tokens.reasoning, 80);
    assert_eq!(subagent.tokens.total(), 1400);

    let tool = &messages[2];
    assert_eq!(tool.model_id, "auto/deepseek-v4.1-flash");
    assert_eq!(tool.provider_id, "magpie");
    assert_eq!(tool.session_id, "aux:tool");
    assert_eq!(tool.agent.as_deref(), Some("aux:tool"));
    assert_eq!(tool.tokens.total(), 360);
}

#[test]
#[serial]
fn alma_scanner_honors_alma_data_dir_and_xdg_data_fallback() {
    let _guard = common::EnvGuard::capture(&["ALMA_DATA_DIR", "XDG_DATA_HOME"]);
    let home = common::temp_home();

    let env_data_dir = home.path().join("custom-alma-server");
    let env_db = env_data_dir.join("chat_threads.db");
    seed_alma_db(&env_db);

    std::env::set_var("ALMA_DATA_DIR", &env_data_dir);
    let scan = scan_all_clients_with_scanner_settings(
        home.path().to_str().unwrap(),
        &["alma".to_string()],
        true,
        &ScannerSettings::default(),
    );
    assert_eq!(scan.alma_db.as_ref(), Some(&env_db));
    assert!(scan.alma_db_paths().contains(&env_db));

    // When ALMA_DATA_DIR is unset, Linux alma-server's ~/.local/share/alma is also discovered.
    std::env::remove_var("ALMA_DATA_DIR");
    let xdg_db = home.path().join(".local/share/alma/chat_threads.db");
    seed_alma_db(&xdg_db);
    let scan_xdg = scan_all_clients_with_scanner_settings(
        home.path().to_str().unwrap(),
        &["alma".to_string()],
        false,
        &ScannerSettings::default(),
    );
    assert_eq!(scan_xdg.alma_db.as_ref(), Some(&xdg_db));
}

#[tokio::test]
#[serial]
async fn alma_sqlite_source_cache_invalidates_on_wal_only_commit() {
    let _guard = common::EnvGuard::capture(&["TOKENS_CONFIG_DIR"]);
    let home = common::temp_home();
    let config_dir = home.path().join("tokens-config");
    std::env::set_var("TOKENS_CONFIG_DIR", &config_dir);

    let app_data = PathBuf::from(
        PathRoot::AppData.resolve_with_env_strategy(home.path().to_str().unwrap(), false),
    );
    let db_path = app_data.join("alma").join("chat_threads.db");
    seed_alma_db(&db_path);

    let make_opts = || LocalParseOptions {
        home_dir: Some(home.path().to_string_lossy().into_owned()),
        use_env_roots: false,
        clients: Some(vec!["alma".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    };

    let first = parse_local_unified_messages_with_pricing(make_opts(), None)
        .await
        .unwrap();
    assert_eq!(first.len(), 3);

    // Append a new row in WAL mode without checkpointing the main DB file.
    let conn = Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute(
        "INSERT INTO usage_records
            (id, message_id, thread_id, model, provider_id, date, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens, total_tokens, timestamp, created_at)
         VALUES
            ('u-wal-2', 'm-2', 'thr-1', 'anthropic-main:claude-sonnet-4-5', 'anthropic-main', '2026-12-21', 800, 200, 0, 0, 0, 1000, '2026-12-21T10:00:00.000Z', '2026-12-21T10:00:00.000Z')",
        [],
    )
    .unwrap();

    let second = parse_local_unified_messages_with_pricing(make_opts(), None)
        .await
        .unwrap();
    assert_eq!(second.len(), 4);
    assert!(second.iter().any(|m| m.tokens.total() == 1000));
    drop(conn);
}
