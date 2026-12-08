mod common;

use std::fs;
use std::path::Path;

use tokens_core::scanner::ScannerSettings;
use tokens_core::{parse_local_unified_messages_with_pricing_uncached, LocalParseOptions};

fn write_claude_transcript(
    home: &Path,
    session_id: &str,
    model: &str,
    timestamp_iso: &str,
    tokens: (i64, i64, i64, i64),
) {
    let (input, output, cache_read, cache_write) = tokens;
    let dir = home.join(".claude/projects/-tmp-workspace");
    fs::create_dir_all(&dir).unwrap();
    let line = serde_json::json!({
        "type": "assistant",
        "sessionId": session_id,
        "entrypoint": "opencode",
        "timestamp": timestamp_iso,
        "requestId": format!("req-{session_id}"),
        "message": {
            "id": format!("msg-{session_id}"),
            "model": model,
            "usage": {
                "input_tokens": input,
                "output_tokens": output,
                "cache_read_input_tokens": cache_read,
                "cache_creation_input_tokens": cache_write
            }
        }
    });
    fs::write(dir.join(format!("{session_id}.jsonl")), format!("{line}\n")).unwrap();
}

fn create_opencode_v2_db(home: &Path) -> rusqlite::Connection {
    let dir = home.join(".local/share/opencode");
    fs::create_dir_all(&dir).unwrap();
    let conn = rusqlite::Connection::open(dir.join("opencode.db")).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY,
            directory TEXT,
            title TEXT
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            type TEXT NOT NULL,
            data TEXT NOT NULL,
            time_updated INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE session_part (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            message_id TEXT NOT NULL,
            data TEXT NOT NULL
        );
        "#,
    )
    .unwrap();
    conn
}

fn options(home: &Path, clients: Option<Vec<&str>>) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_str().unwrap().to_string()),
        use_env_roots: false,
        clients: clients.map(|list| list.into_iter().map(str::to_string).collect()),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    }
}

#[tokio::test]
async fn opencode_claude_agent_yields_to_local_claude_transcripts_across_schema_generations() {
    let home_dir = common::temp_home();
    let home = home_dir.path();
    let conn = create_opencode_v2_db(home);

    // 1. OpenCode 2.4.1+: `native.sessionID` lives in `session_part.data`,
    //    while `session_message.data` has an empty `content` array.
    let ts_part = 1795737600000_i64; // 2026-11-27T00:00:00Z
    write_claude_transcript(
        home,
        "claude-native-part-1",
        "claude-sonnet-4-6",
        "2026-11-27T00:00:00.000Z",
        (1000, 3000, 500_000, 20_000),
    );
    conn.execute(
        "INSERT INTO session_v2 (id, directory, title) VALUES ('oc-sess-part', '/tmp/ws', 'part')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message (id, session_id, type, data, time_updated) VALUES (?1, ?2, 'assistant', ?3, ?4)",
        rusqlite::params![
            "oc-msg-part",
            "oc-sess-part",
            serde_json::json!({
                "model": { "id": "sonnet", "providerID": "claude_agent" },
                "content": [],
                "tokens": { "input": 1000, "output": 1200, "reasoning": 1800, "cache": { "read": 500_000, "write": 20_000 } },
                "time": { "created": ts_part }
            })
            .to_string(),
            ts_part
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part (id, session_id, message_id, data) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            "part-1",
            "oc-sess-part",
            "oc-msg-part",
            serde_json::json!({
                "type": "step-finish",
                "metadata": { "native": { "sessionID": "claude-native-part-1" } }
            })
            .to_string()
        ],
    )
    .unwrap();

    // 2. Older OpenCode 2.x: `native.sessionID` embedded directly in `session_message.data`.
    let ts_msg = 1795741200000_i64; // 2026-11-27T01:00:00Z
    write_claude_transcript(
        home,
        "claude-native-msg-2",
        "claude-haiku-4-5",
        "2026-11-27T01:00:00.000Z",
        (500, 1500, 100_000, 5_000),
    );
    conn.execute(
        "INSERT INTO session_v2 (id, directory, title) VALUES ('oc-sess-msg', '/tmp/ws', 'msg')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message (id, session_id, type, data, time_updated) VALUES (?1, ?2, 'assistant', ?3, ?4)",
        rusqlite::params![
            "oc-msg-inline",
            "oc-sess-msg",
            serde_json::json!({
                "model": { "id": "haiku", "providerID": "claude-agent" },
                "content": [{ "type": "text", "native": { "sessionID": "claude-native-msg-2" } }],
                "tokens": { "input": 500, "output": 400, "reasoning": 1100, "cache": { "read": 100_000, "write": 5_000 } },
                "time": { "created": ts_msg }
            })
            .to_string(),
            ts_msg
        ],
    )
    .unwrap();

    // 3. Fallback when `native.sessionID` is absent: exact token tuple (with
    //    output + reasoning == claude.output) within 10 minutes yields to Claude.
    let ts_fallback = 1795744800000_i64; // 2026-11-27T02:00:00Z
    write_claude_transcript(
        home,
        "claude-fallback-3",
        "claude-opus-4-6",
        "2026-11-27T02:00:05.000Z",
        (777, 2222, 333_333, 44_444),
    );
    conn.execute(
        "INSERT INTO session_v2 (id, directory, title) VALUES ('oc-sess-fallback', '/tmp/ws', 'fb')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message (id, session_id, type, data, time_updated) VALUES (?1, ?2, 'assistant', ?3, ?4)",
        rusqlite::params![
            "oc-msg-fallback",
            "oc-sess-fallback",
            serde_json::json!({
                "model": { "id": "opus", "providerID": "claude_agent" },
                "tokens": { "input": 777, "output": 1000, "reasoning": 1222, "cache": { "read": 333_333, "write": 44_444 } },
                "time": { "created": ts_fallback }
            })
            .to_string(),
            ts_fallback
        ],
    )
    .unwrap();

    // 4. Older `claude_agent` session whose Claude transcript was already pruned (>30d):
    //    MUST be preserved under `opencode` so historical usage is not lost.
    let ts_pruned = 1790000000000_i64;
    conn.execute(
        "INSERT INTO session_v2 (id, directory, title) VALUES ('oc-sess-pruned', '/tmp/ws', 'old')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message (id, session_id, type, data, time_updated) VALUES (?1, ?2, 'assistant', ?3, ?4)",
        rusqlite::params![
            "oc-msg-pruned",
            "oc-sess-pruned",
            serde_json::json!({
                "model": { "id": "sonnet", "providerID": "claude_agent" },
                "tokens": { "input": 999, "output": 888, "reasoning": 0, "cache": { "read": 77_000, "write": 6_000 } },
                "time": { "created": ts_pruned }
            })
            .to_string(),
            ts_pruned
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part (id, session_id, message_id, data) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            "part-pruned",
            "oc-sess-pruned",
            "oc-msg-pruned",
            serde_json::json!({
                "metadata": { "native": { "sessionID": "deleted-claude-transcript" } }
            })
            .to_string()
        ],
    )
    .unwrap();

    // 5. Ordinary non-claude_agent OpenCode session: untouched.
    conn.execute(
        "INSERT INTO session_v2 (id, directory, title) VALUES ('oc-sess-direct', '/tmp/ws', 'direct')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message (id, session_id, type, data, time_updated) VALUES (?1, ?2, 'assistant', ?3, ?4)",
        rusqlite::params![
            "oc-msg-direct",
            "oc-sess-direct",
            serde_json::json!({
                "model": { "id": "gpt-5", "providerID": "openai" },
                "tokens": { "input": 200, "output": 300, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
                "time": { "created": ts_part }
            })
            .to_string(),
            ts_part
        ],
    )
    .unwrap();
    drop(conn);

    // Combined scan (`opencode` + `claude`): 3 Claude transcripts + 2 non-overlapping OpenCode rows.
    let all = parse_local_unified_messages_with_pricing_uncached(
        options(home, Some(vec!["opencode", "claude"])),
        None,
    )
    .await
    .unwrap();

    let claude_msgs: Vec<_> = all.iter().filter(|m| m.client == "claude").collect();
    let opencode_msgs: Vec<_> = all.iter().filter(|m| m.client == "opencode").collect();

    assert_eq!(
        claude_msgs.len(),
        3,
        "all 3 Claude transcripts should remain"
    );
    assert_eq!(
        opencode_msgs.len(),
        2,
        "only the pruned historical claude_agent row and direct openai row should remain in opencode: {:?}",
        opencode_msgs
            .iter()
            .map(|m| (&m.session_id, &m.model_id, &m.provider_id))
            .collect::<Vec<_>>()
    );
    assert!(opencode_msgs
        .iter()
        .any(|m| m.session_id == "oc-sess-pruned"));
    assert!(opencode_msgs
        .iter()
        .any(|m| m.session_id == "oc-sess-direct"));

    // OpenCode-only scan: must STILL suppress duplicates covered by local Claude
    // transcripts without emitting any Claude messages.
    let opencode_only = parse_local_unified_messages_with_pricing_uncached(
        options(home, Some(vec!["opencode"])),
        None,
    )
    .await
    .unwrap();

    assert!(
        opencode_only.iter().all(|m| m.client == "opencode"),
        "opencode-only scan must not emit claude messages"
    );
    assert_eq!(opencode_only.len(), 2);
    assert!(opencode_only
        .iter()
        .any(|m| m.session_id == "oc-sess-pruned"));
    assert!(opencode_only
        .iter()
        .any(|m| m.session_id == "oc-sess-direct"));
}
