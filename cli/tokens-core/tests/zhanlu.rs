mod common;

use rusqlite::{params, Connection};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use tokens_core::scanner::{scan_all_clients_with_scanner_settings, ScannerSettings};
use tokens_core::{
    parse_local_unified_messages_with_pricing_uncached, ClientId, LocalParseOptions,
};

fn seed_zhanlu_db(db_path: &Path) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE session (
            id TEXT PRIMARY KEY,
            directory TEXT NOT NULL,
            title TEXT
        );
        INSERT INTO session (id, directory, title) VALUES
            ('ses_zhanlu_1', '/Users/me/project', 'Zhanlu session');
        "#,
    )
    .unwrap();
    seed_zhanlu_assistant_row(&conn, "msg_zhanlu_1", "ses_zhanlu_1");
    drop(conn);
}

fn seed_zhanlu_assistant_row(conn: &Connection, id: &str, session_id: &str) {
    let data = r#"{
        "id": "msg_zhanlu_embedded_1",
        "sessionID": "ses_zhanlu_1",
        "role": "assistant",
        "modelID": "moma/glm-5.3",
        "providerID": "zhanlu",
        "cost": 0.25,
        "agent": "build",
        "tokens": {
            "input": 1000,
            "output": 200,
            "reasoning": 40,
            "cache": {"read": 500, "write": 100}
        },
        "time": {"created": 1790000000123.0, "completed": 1790000001000.0}
    }"#;
    conn.execute(
        "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
        params![id, session_id, data],
    )
    .unwrap();
}

#[test]
fn zhanlu_scanner_discovers_default_and_channel_suffixed_dbs() {
    let home = common::temp_home();
    let data_dir = home.path().join(".local/share/zhanlu");
    let default_db = data_dir.join("zhanlu.db");
    let canary_db = data_dir.join("zhanlu-canary.db");
    seed_zhanlu_db(&default_db);
    seed_zhanlu_db(&canary_db);
    // Sidecars and unrelated files in the same directory are ignored.
    fs::write(data_dir.join("zhanlu.db-wal"), b"wal").unwrap();
    fs::write(data_dir.join("zhanlu.db-shm"), b"shm").unwrap();
    fs::write(data_dir.join("notes.db"), b"not a zhanlu db").unwrap();

    let scan = scan_all_clients_with_scanner_settings(
        home.path().to_str().unwrap(),
        &["zhanlu".to_string()],
        false,
        &ScannerSettings::default(),
    );

    assert_eq!(scan.zhanlu_dbs, vec![canary_db, default_db]);
    assert!(
        scan.opencode_dbs.is_empty(),
        "zhanlu databases must not be discovered as OpenCode"
    );
    assert!(scan.files[ClientId::Zhanlu as usize].is_empty());
}

#[test]
fn zhanlu_scanner_merges_user_configured_zhanlu_db_paths() {
    let home = common::temp_home();
    let data_dir = home.path().join(".local/share/zhanlu");
    let default_db = data_dir.join("zhanlu.db");
    seed_zhanlu_db(&default_db);

    // An archived store outside the data dir, pinned via `zhanluDbPaths`.
    let archived_db = home.path().join("archived-zhanlu/zhanlu-batch.db");
    seed_zhanlu_db(&archived_db);
    // Same file spelled twice, plus a sidecar and a stale path: only one copy
    // of the real database may survive.
    let sidecar = home.path().join("archived-zhanlu/zhanlu-batch.db-wal");
    fs::write(&sidecar, b"wal").unwrap();
    let missing = home.path().join("archived-zhanlu/missing.db");

    let settings = ScannerSettings {
        zhanlu_db_paths: vec![archived_db.clone(), archived_db.clone(), sidecar, missing],
        ..ScannerSettings::default()
    };
    let scan = scan_all_clients_with_scanner_settings(
        home.path().to_str().unwrap(),
        &["zhanlu".to_string()],
        false,
        &settings,
    );

    assert_eq!(scan.zhanlu_dbs, vec![default_db, archived_db]);
}

#[tokio::test]
async fn zhanlu_parses_as_its_own_client_and_is_filtered_like_any_other() {
    let home = common::temp_home();
    let db_path = home.path().join(".local/share/zhanlu/zhanlu.db");
    seed_zhanlu_db(&db_path);

    let options = |clients: Option<Vec<String>>| LocalParseOptions {
        home_dir: Some(home.path().to_string_lossy().into_owned()),
        use_env_roots: false,
        clients,
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    };

    assert!(ClientId::Zhanlu.submit_default());

    let mut messages =
        parse_local_unified_messages_with_pricing_uncached(options(Some(vec!["zhanlu".into()])), None)
            .await
            .unwrap();
    assert_eq!(messages.len(), 1);
    let message = &messages.remove(0);
    assert_eq!(message.client, "zhanlu");
    assert_eq!(message.model_id, "moma/glm-5.3");
    assert_eq!(message.provider_id, "zhanlu");
    assert_eq!(message.session_id, "ses_zhanlu_1");
    assert_eq!(message.session_title.as_deref(), Some("Zhanlu session"));
    assert_eq!(message.tokens.input, 1000);
    assert_eq!(message.tokens.output, 200);
    assert_eq!(message.tokens.reasoning, 40);
    assert_eq!(message.tokens.cache_read, 500);
    assert_eq!(message.tokens.cache_write, 100);
    assert_eq!(message.cost, 0.25);

    // Asking for OpenCode only must not pick up zhanlu usage, and an
    // unfiltered parse must still attribute the row to zhanlu.
    let opencode_only = parse_local_unified_messages_with_pricing_uncached(
        options(Some(vec!["opencode".into()])),
        None,
    )
    .await
    .unwrap();
    assert!(opencode_only.is_empty());

    let all = parse_local_unified_messages_with_pricing_uncached(options(None), None)
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].client, "zhanlu");
}

#[test]
fn zhanlu_extra_scan_paths_map_does_not_walk_directories_as_session_files() {
    // `extraScanPaths.zhanlu` is not a supported file-walk root: databases
    // outside the data dir are pinned through `zhanluDbPaths`.
    let home = common::temp_home();
    let extra_dir = home.path().join("extra-zhanlu");
    fs::create_dir_all(&extra_dir).unwrap();
    seed_zhanlu_db(&extra_dir.join("zhanlu.db"));

    let mut extra_scan_paths = BTreeMap::new();
    extra_scan_paths.insert("zhanlu".to_string(), vec![extra_dir.clone()]);
    let settings = ScannerSettings {
        extra_scan_paths,
        ..ScannerSettings::default()
    };
    let scan = scan_all_clients_with_scanner_settings(
        home.path().to_str().unwrap(),
        &["zhanlu".to_string()],
        false,
        &settings,
    );
    assert!(scan.zhanlu_dbs.is_empty());
    assert!(scan.files[ClientId::Zhanlu as usize].is_empty());
}
