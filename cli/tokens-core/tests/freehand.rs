//! Freehand sessions end to end: discovered under `~/.freehand/sessions`,
//! parsed from the sibling call trace with per-day attribution, and reported
//! as `freehand`.

mod common;

use std::path::Path;

use tokens_core::scanner::{ScannerSettings, scan_all_clients_with_scanner_settings};
use tokens_core::{
    ClientId, LocalParseOptions, UnifiedMessage, parse_local_unified_messages_with_pricing_uncached,
};

const SESSION_ID: &str = "20261211-141354-406d54";
const FRAME_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const FRAME_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MESSAGE_BLOB: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

fn options(home: &Path, client: &str) -> LocalParseOptions {
    LocalParseOptions {
        home_dir: Some(home.to_string_lossy().into_owned()),
        use_env_roots: false,
        clients: Some(vec![client.to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    }
}

fn write_file(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn total_tokens(messages: &[UnifiedMessage]) -> i64 {
    messages.iter().map(|message| message.tokens.total()).sum()
}

#[tokio::test]
async fn freehand_sessions_are_discovered_and_attributed_from_the_trace() {
    let home = common::temp_home();
    let session_dir = home.path().join(".freehand/sessions").join(SESSION_ID);
    write_file(
        &session_dir.join("session.json"),
        &format!(
            r#"{{"id":"{SESSION_ID}","cwd":"/home/user/repo","created":"2026-12-11T14:13:54+0900","title":"Fix parser"}}"#
        ),
    );
    write_file(
        &session_dir.join("config.json"),
        r#"{"provider":"openai-chat","model":"gpt-5.1","api_base":"https://api.openai.com/v1"}"#,
    );
    // The session's own state/meta.json is not a session entry point.
    write_file(
        &session_dir.join(".state/meta.json"),
        r#"{"t0":1796966035.0,"model_calls":99,"input_tokens":999999,"output_tokens":999999}"#,
    );

    let trace_dir = home.path().join(".freehand/trace").join(SESSION_ID);
    write_file(
        &trace_dir.join("blobs.jsonl"),
        &format!(
            "{{\"h\":\"{MESSAGE_BLOB}\",\"v\":{{\"role\":\"user\",\"content\":\"ignored\"}}}}\n\
             {{\"h\":\"{FRAME_A}\",\"v\":{{\"model\":\"gpt-5.1\",\"messages\":\"<items>\"}}}}\n\
             {{\"h\":\"{FRAME_B}\",\"v\":{{\"model\":\"claude-sonnet-4-6\",\"messages\":\"<items>\"}}}}\n"
        ),
    );
    write_file(
        &trace_dir.join("requests.jsonl"),
        &format!(
            "{{\"n\":1,\"kind\":\"request\",\"ts\":1796966035.0,\"turn\":1,\"frame\":\"{FRAME_A}\"}}\n\
             {{\"n\":1,\"kind\":\"response\",\"ts\":1796966036.0,\"ok\":false,\"status\":429}}\n\
             {{\"n\":2,\"kind\":\"request\",\"ts\":1796966100.0,\"turn\":2,\"frame\":\"{FRAME_A}\"}}\n\
             {{\"n\":2,\"kind\":\"response\",\"ts\":1796966101.0,\"ok\":true,\"usage\":{{\"input_tokens\":1000,\"input_tokens_details\":{{\"cached_tokens\":400,\"cache_write_tokens\":100}},\"output_tokens\":80,\"output_tokens_details\":{{\"reasoning_tokens\":30}}}}}}\n\
             {{\"n\":3,\"kind\":\"request\",\"ts\":1796966500.0,\"turn\":3,\"frame\":\"{FRAME_B}\"}}\n\
             {{\"n\":3,\"kind\":\"response\",\"ts\":1796966502.0,\"ok\":true,\"usage\":{{\"input_tokens\":500,\"input_tokens_details\":{{\"cached_tokens\":0,\"cache_write_tokens\":0}},\"output_tokens\":20,\"output_tokens_details\":{{\"reasoning_tokens\":0}}}}}}\n"
        ),
    );

    // A session written before the call trace existed falls back to meta.json.
    let legacy_dir = home
        .path()
        .join(".freehand/sessions/20261201-090000-legacy");
    write_file(
        &legacy_dir.join("session.json"),
        r#"{"id":"20261201-090000-legacy","cwd":"/home/user/repo","created":"2026-12-01T09:00:00+0900"}"#,
    );
    write_file(
        &legacy_dir.join("config.json"),
        r#"{"provider":"openai-responses","model":"gpt-5.1"}"#,
    );
    write_file(
        &legacy_dir.join(".state/meta.json"),
        r#"{"t0":1796083200.0,"model_calls":2,"input_tokens":200,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":40,"reasoning_tokens":0}"#,
    );

    let scan = scan_all_clients_with_scanner_settings(
        home.path().to_str().unwrap(),
        &["freehand".to_string()],
        false,
        &ScannerSettings::default(),
    );
    assert_eq!(scan.get(ClientId::Freehand).len(), 2);

    let messages =
        parse_local_unified_messages_with_pricing_uncached(options(home.path(), "freehand"), None)
            .await
            .expect("uncached local parse");
    assert_eq!(messages.len(), 3);
    assert!(messages.iter().all(|message| message.client == "freehand"));
    // Two trace calls for the first session plus one meta fallback message.
    assert_eq!(total_tokens(&messages), 1080 + 520 + 240);

    let first_session: Vec<&UnifiedMessage> = messages
        .iter()
        .filter(|message| message.session_id == SESSION_ID)
        .collect();
    assert_eq!(first_session.len(), 2);
    assert!(
        first_session
            .iter()
            .any(|message| message.model_id == "gpt-5.1"
                && message.provider_id == "openai"
                && message.tokens.input == 500
                && message.tokens.cache_read == 400
                && message.tokens.cache_write == 100
                && message.tokens.output == 50
                && message.tokens.reasoning == 30)
    );
    assert!(
        first_session
            .iter()
            .any(|message| message.model_id == "claude-sonnet-4-6"
                && message.provider_id == "anthropic"
                && message.tokens.total() == 520)
    );
    assert!(
        first_session
            .iter()
            .all(|message| message.session_title.as_deref() == Some("Fix parser"))
    );

    let legacy = messages
        .iter()
        .find(|message| message.session_id == "20261201-090000-legacy")
        .expect("meta fallback message");
    assert_eq!(legacy.model_id, "gpt-5.1");
    assert_eq!(legacy.tokens.total(), 240);
    assert_eq!(legacy.message_count, 2);

    // Freehand usage never leaks into another client lane.
    let codex =
        parse_local_unified_messages_with_pricing_uncached(options(home.path(), "codex"), None)
            .await
            .expect("uncached codex parse");
    assert!(codex.is_empty());
}
