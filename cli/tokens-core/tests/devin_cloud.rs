mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serial_test::serial;
use tokens_core::pricing::{litellm::ModelPricing, PricingService};
use tokens_core::scanner::ScannerSettings;
use tokens_core::sessions::devin_cloud::{credentials_identity, DevinCloudCredentials};
use tokens_core::{parse_local_unified_messages_with_pricing_uncached, LocalParseOptions};

struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn capture(keys: &[&'static str]) -> Self {
        Self(
            keys.iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect(),
        )
    }

    fn remove(&self, key: &'static str) {
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn config_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        home.join("AppData/Roaming/tokens")
    }
    #[cfg(not(target_os = "windows"))]
    {
        home.join(".config/tokens")
    }
}

fn write_devin_cloud_cache(home: &Path, json: &str) -> PathBuf {
    let dir = config_dir(home).join("devin-cloud-cache");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("usage.json");
    fs::write(&path, json).unwrap();
    path
}

fn isolate_devin_cloud_environment() -> EnvGuard {
    let guard = EnvGuard::capture(&["DEVIN_API_KEY"]);
    guard.remove("DEVIN_API_KEY");
    guard
}

fn devin_cloud_options(home: &Path) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_str().unwrap().to_string()),
        use_env_roots: false,
        clients: Some(vec!["devin-cloud".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    }
}

fn make_pricing_service() -> PricingService {
    let mut litellm_data = HashMap::new();
    litellm_data.insert(
        "claude-opus-4-6".to_string(),
        ModelPricing {
            input_cost_per_token: Some(0.000001),
            output_cost_per_token: Some(0.00001),
            cache_read_input_token_cost: Some(0.0000001),
            cache_creation_input_token_cost: Some(0.000002),
            ..Default::default()
        },
    );
    PricingService::new(litellm_data, HashMap::new())
}

const CACHE: &str = r#"{
    "version": 1,
    "syncedAt": "2026-11-14T12:00:00.000Z",
    "items": [
        {
            "timestamp": "2026-11-14",
            "session_id": "session-cloud-1",
            "user_id": "user-1",
            "user_email": "devin@example.com",
            "model_uid": "claude-opus-4-6",
            "consumption": {"message_count": 4, "user_message_count": 2},
            "tokens": {"input_tokens": 1000, "output_tokens": 100,
                "cache_read_tokens": 6000, "cache_write_tokens": 500}
        },
        {
            "timestamp": "2026-11-14",
            "session_id": "session-cloud-acu",
            "model_uid": "claude-opus-4-6",
            "consumption": {"billed_acus": 1.5, "message_count": 3}
        }
    ],
    "metadata": {"billing_strategy": "DOLLARS"}
}"#;

#[tokio::test]
#[serial]
async fn devin_cloud_cache_is_discovered_parsed_and_priced() {
    let _guard = isolate_devin_cloud_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    let cache_path = write_devin_cloud_cache(home, CACHE);

    let pricing = make_pricing_service();
    let messages = parse_local_unified_messages_with_pricing_uncached(
        devin_cloud_options(home),
        Some(&pricing),
    )
    .await
    .unwrap();

    assert_eq!(messages.len(), 1);
    let message = &messages[0];
    assert_eq!(message.client.as_str(), "devin-cloud");
    assert_eq!(message.session_id.as_str(), "session-cloud-1");
    assert_eq!(message.model_id.as_str(), "claude-opus-4-6");
    assert_eq!(message.tokens.input, 1000);
    assert_eq!(message.tokens.output, 100);
    assert_eq!(message.tokens.cache_read, 6000);
    assert_eq!(message.tokens.cache_write, 500);
    let expected = 1000.0 * 0.000001 + 100.0 * 0.00001 + 6000.0 * 0.0000001 + 500.0 * 0.000002;
    assert!(
        (message.cost - expected).abs() < 1e-9,
        "cost {} != {expected}",
        message.cost
    );

    // The credit-only row is retained in the raw cache but never becomes a
    // zero-token usage row.
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(cache_path).unwrap()).unwrap();
    assert_eq!(raw["items"].as_array().unwrap().len(), 2);
    assert!(!messages
        .iter()
        .any(|message| message.session_id == "session-cloud-acu"));
}

#[tokio::test]
#[serial]
async fn devin_cloud_rows_yield_to_local_devin_cli_and_desktop_session_ids() {
    let _guard = isolate_devin_cloud_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();

    let mut cache: serde_json::Value = serde_json::from_str(CACHE).unwrap();
    {
        let items = cache["items"].as_array_mut().unwrap();
        items.insert(
            1,
            serde_json::json!({
                "timestamp": "2026-11-14",
                "session_id": "session-cloud-only",
                "model_uid": "claude-opus-4-6",
                "tokens": {"input_tokens": 10, "output_tokens": 2,
                    "cache_read_tokens": 0, "cache_write_tokens": 0}
            }),
        );
        items.insert(
            2,
            serde_json::json!({
                "timestamp": "2026-11-14",
                "session_id": "session-cloud-cli",
                "model_uid": "claude-opus-4-6",
                "tokens": {"input_tokens": 20, "output_tokens": 3,
                    "cache_read_tokens": 0, "cache_write_tokens": 0}
            }),
        );
    }
    write_devin_cloud_cache(home, &serde_json::to_string(&cache).unwrap());

    let cli_dir = home.join(".local/share/devin/cli");
    fs::create_dir_all(&cli_dir).unwrap();
    let conn = rusqlite::Connection::open(cli_dir.join("sessions.db")).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sessions (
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
        );
        INSERT INTO sessions (id, working_directory, backend_type, model, title, agent_mode, created_at, last_activity_at)
        VALUES ('session-cloud-cli', '/tmp/project', 'windsurf', 'claude-opus-4-6', NULL, 'accept-edits', 1, 1);
        INSERT INTO message_nodes (session_id, node_id, chat_message, metadata, created_at)
        VALUES (
            'session-cloud-cli',
            1,
            '{"role":"assistant","metadata":{"generation_model":"claude-opus-4-6","metrics":{"input_tokens":20,"output_tokens":3}}}',
            NULL,
            1767316800
        );
        "#,
    )
    .unwrap();
    drop(conn);

    let desktop_dir = home.join("Library/Application Support/Devin/User/acp-events");
    fs::create_dir_all(&desktop_dir).unwrap();
    fs::write(
        desktop_dir.join("session-cloud-1.ndjson"),
        r#"{"providerId":"devin-cli","notification":{"content":{"text":"hello"},"metadata":{"input_tokens":100,"output_tokens":50,"generation_model":"claude-opus-4-6","created_at":"2026-11-14T12:00:00Z"}}}
"#,
    )
    .unwrap();

    let messages =
        parse_local_unified_messages_with_pricing_uncached(devin_cloud_options(home), None)
            .await
            .unwrap();

    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].client.as_str(), "devin-cloud");
    assert_eq!(messages[0].session_id.as_str(), "session-cloud-only");
}

#[tokio::test]
#[serial]
async fn devin_cloud_cache_requires_matching_credential_scope() {
    let _guard = isolate_devin_cloud_environment();
    let home_dir = common::temp_home();
    let home = home_dir.path();
    let credentials = DevinCloudCredentials {
        api_key: "devin_test_key".to_string(),
        user_ids: vec!["devin@example.com".to_string()],
        created_at: "2026-11-14T00:00:00Z".to_string(),
    };
    let mut cache: serde_json::Value = serde_json::from_str(CACHE).unwrap();
    cache["identity"] = serde_json::json!(credentials_identity(&credentials));
    let cache_path = write_devin_cloud_cache(home, &serde_json::to_string(&cache).unwrap());
    let cache_dir = cache_path.parent().unwrap();
    fs::write(
        cache_dir.join("credentials.json"),
        serde_json::to_string(&credentials).unwrap(),
    )
    .unwrap();

    let messages =
        parse_local_unified_messages_with_pricing_uncached(devin_cloud_options(home), None)
            .await
            .unwrap();
    assert_eq!(messages.len(), 1);

    cache["identity"] = serde_json::json!("other-scope");
    fs::write(&cache_path, serde_json::to_string(&cache).unwrap()).unwrap();
    let messages =
        parse_local_unified_messages_with_pricing_uncached(devin_cloud_options(home), None)
            .await
            .unwrap();
    assert!(messages.is_empty());
}
