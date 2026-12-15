mod common;

use std::fs;
use tokens_core::scanner::ScannerSettings;
use tokens_core::{
    parse_local_unified_messages_with_pricing_uncached, ClientId, LocalParseOptions,
};

#[tokio::test]
async fn vibe_counts_each_completion_once_at_its_segment_time() {
    let home = common::temp_home();
    let session = home.path().join(".vibe/logs/session/unified/folder");
    fs::create_dir_all(session.join("journal")).unwrap();
    fs::create_dir_all(session.join("generations/3")).unwrap();
    fs::write(
        session.join("meta.json"),
        r#"{"session_id":"session-1","origin_directory":"/repos/demo",
            "start_time":"2026-11-24T09:05:11.939000+08:00","end_time":"2026-11-27T10:00:00Z",
            "config":{"active_model":"alias","model_name":"deepseek-v4-1-flash-1017"}}"#,
    )
    .unwrap();
    fs::write(
        session.join("generations/3/manifest.json"),
        r#"{"created_at":"2026-11-26T14:30:03.261Z","recovery_journal_segment":{"path":"journal/42.jsonl"}}"#,
    ).unwrap();
    let completion = r#"{"type":"action_result","record_sha256":"abc","payload":{"result":{"type":"completion_succeeded","result":{"usage":{"input_tokens":12066,"output_tokens":137,"cached_input_tokens":100,"cache_write_tokens":20,"reasoning_tokens":129,"total_tokens":12203}}}}}"#;
    let echo = r#"{"type":"core_input","payload":{"input":{"command":{"result":{"usage":{"input_tokens":12066,"output_tokens":137}}}}}}"#;
    fs::write(
        session.join("journal/42.jsonl"),
        format!("{completion}\n{echo}\n{{broken\n"),
    )
    .unwrap();
    fs::write(
        session.join("journal/73.jsonl"),
        format!("{completion}\n{}", r#"{"type":"action_result","payload":{"result":{"result":{"usage":{"input_tokens":2,"output_tokens":3,"reasoning_tokens":9}}}}}"#),
    ).unwrap();

    assert!(ClientId::Vibe.submit_default());
    let options = LocalParseOptions {
        home_dir: Some(home.path().to_string_lossy().into_owned()),
        use_env_roots: false,
        clients: Some(vec!["vibe".to_string()]),
        since: None,
        until: None,
        year: None,
        scanner_settings: ScannerSettings::default(),
    };
    let mut messages = parse_local_unified_messages_with_pricing_uncached(options, None)
        .await
        .unwrap();
    messages.sort_by_key(|message| message.timestamp);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].timestamp, 1795482311939);
    assert_eq!(messages[0].tokens.total(), 5);
    assert_eq!(messages[0].tokens.reasoning, 3);
    let call = &messages[1];
    assert_eq!(call.timestamp, 1795703403261);
    assert_eq!(call.client, "vibe");
    assert_eq!(call.session_id, "session-1");
    assert_eq!(call.workspace_label.as_deref(), Some("demo"));
    assert_eq!(call.model_id, "deepseek-v4-1-flash-1017");
    assert_eq!(call.provider_id, "alias");
    assert_eq!(call.tokens.input, 11946);
    assert_eq!(call.tokens.cache_read, 100);
    assert_eq!(call.tokens.cache_write, 20);
    assert_eq!(call.tokens.output, 8);
    assert_eq!(call.tokens.reasoning, 129);
    assert_eq!(call.tokens.total(), 12203);
}
