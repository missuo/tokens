use crate::commands::autosubmit;
use crate::{auth, device, paths, t, tr};
use anyhow::Result;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusProcessKind {
    Serve,
}

impl StatusProcessKind {
    fn as_str(self) -> &'static str {
        match self {
            StatusProcessKind::Serve => "serve",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusProcess {
    pid: u32,
    kind: &'static str,
    command: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusAuth {
    logged_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    credentials_path: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusDevice {
    configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'static str>,
    path: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusPaths {
    config_dir: String,
    cache_dir: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusService {
    serve_running: bool,
    serve_pids: Vec<u32>,
    interval_minutes: u64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusReport {
    api_url: String,
    auth: StatusAuth,
    device: StatusDevice,
    paths: StatusPaths,
    service: StatusService,
    autosubmit: autosubmit::StatusOutput,
    processes: Vec<StatusProcess>,
    notes: Vec<String>,
}

pub(crate) fn resolve_serve_interval_minutes(interval_min: Option<u64>) -> u64 {
    resolve_serve_interval_minutes_with_env(
        interval_min,
        std::env::var("TOKENS_SUBMIT_INTERVAL").ok().as_deref(),
    )
}

fn resolve_serve_interval_minutes_with_env(
    interval_min: Option<u64>,
    env_value: Option<&str>,
) -> u64 {
    interval_min
        .or_else(|| env_value.and_then(|v| v.trim().parse::<u64>().ok()))
        .filter(|m| *m >= 1)
        .unwrap_or(30)
}

#[cfg(not(target_os = "windows"))]
fn classify_status_process_command(command: &str) -> Option<StatusProcessKind> {
    let lower = command.to_ascii_lowercase();
    let has_tokens_binary = lower.starts_with("tokens ")
        || lower.starts_with("tokens ")
        || lower.contains("/tokens ")
        || lower.contains("/tokens ")
        || lower.contains("/tokens/bin/tokens ")
        || lower.contains("/target/debug/tokens ")
        || lower.contains("/target/release/tokens ")
        || lower.contains("/target/debug/tokens ")
        || lower.contains("/target/release/tokens ");

    if !has_tokens_binary {
        return None;
    }

    if lower.split_whitespace().any(|part| part == "serve") {
        return Some(StatusProcessKind::Serve);
    }

    None
}

#[cfg(not(target_os = "windows"))]
fn parse_status_process_line(line: &str) -> Option<StatusProcess> {
    let trimmed = line.trim_start();
    let (pid, command) = trimmed.split_once(char::is_whitespace)?;
    let pid = pid.parse::<u32>().ok()?;
    let command = command.trim().to_string();
    let kind = classify_status_process_command(&command)?;
    Some(StatusProcess {
        pid,
        kind: kind.as_str(),
        command,
    })
}

#[cfg(not(target_os = "windows"))]
fn parse_status_processes(output: &str) -> Vec<StatusProcess> {
    output
        .lines()
        .filter_map(parse_status_process_line)
        .collect()
}

/// Whether a `tokens.exe` command line runs `serve`. Only the subcommand counts,
/// because the program's path or a wrapped prompt may contain the word too.
#[cfg(any(test, target_os = "windows"))]
fn is_windows_serve_command(command: &str) -> bool {
    let (_program, args) = match command.strip_prefix('"') {
        Some(rest) => rest.split_once('"'),
        None => command.split_once(char::is_whitespace),
    }
    .unwrap_or_default();
    let mut args = args.split_whitespace();
    // `--lang` is the only flag that can come before the subcommand.
    let subcommand = match args.next() {
        Some("--lang") => args.nth(1),
        Some(arg) if arg.starts_with("--lang=") => args.next(),
        arg => arg,
    };
    subcommand == Some("serve")
}

/// `ConvertTo-Json` prints an array for several processes, an object for one
/// and nothing for none.
#[cfg(any(test, target_os = "windows"))]
fn parse_windows_status_processes(output: &str) -> Vec<StatusProcess> {
    let items = match serde_json::from_str(output) {
        Ok(serde_json::Value::Array(items)) => items,
        Ok(item) => vec![item],
        Err(_) => Vec::new(),
    };
    items
        .iter()
        .filter_map(|item| {
            let pid = u32::try_from(item.get("ProcessId")?.as_u64()?).ok()?;
            let command = item.get("CommandLine")?.as_str()?.trim();
            is_windows_serve_command(command).then(|| StatusProcess {
                pid,
                kind: StatusProcessKind::Serve.as_str(),
                command: command.to_string(),
            })
        })
        .collect()
}

// Drain the pipes while the query runs and terminate the child on timeout.
fn process_output(command: &mut Command, timeout: Duration) -> Option<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let output = runtime.block_on(async {
        tokio::time::timeout(timeout, command.kill_on_drop(true).output())
            .await
            .ok()?
            .ok()
    })?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(target_os = "windows")]
fn detect_status_processes() -> Option<Vec<StatusProcess>> {
    // PowerShell prints in the console code page, where characters such as 表
    // can end in a backslash byte and break the JSON, so all but ASCII is escaped.
    let script = r#"$ErrorActionPreference = 'Stop'; $json = Get-CimInstance Win32_Process -Filter "Name = 'tokens.exe'" | Select-Object ProcessId,CommandLine | ConvertTo-Json -Compress; [regex]::Replace($json, '[^ -~]', { '\u{0:x4}' -f [int][char]$args[0].Value })"#;
    let output = process_output(
        Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", script]),
        Duration::from_secs(5),
    )?;
    Some(parse_windows_status_processes(&output))
}

#[cfg(not(target_os = "windows"))]
fn detect_status_processes() -> Option<Vec<StatusProcess>> {
    let output = process_output(
        Command::new("ps").args(["-axo", "pid=,command="]),
        Duration::from_secs(5),
    )?;
    Some(parse_status_processes(&output))
}

/// Names the command the docs page gives for `os`, unless something already
/// submits in the background.
fn start_service_note(os: &str, serve_running: bool, autosubmit_enabled: bool) -> Option<String> {
    if serve_running || autosubmit_enabled {
        return None;
    }
    let command = match os {
        "macos" => "brew services start tokens",
        "windows" => "tokens autosubmit enable --interval 30m",
        _ => "systemctl --user enable --now tokens",
    };
    Some(tr!("commands.status.noteStartService", command = command))
}

fn autosubmit_lines(autosubmit: &autosubmit::StatusOutput) -> Vec<String> {
    if !autosubmit.enabled {
        return vec![t!("commands.status.autosubmitOff").to_string()];
    }
    let scheduler = autosubmit
        .scheduler
        .as_deref()
        .unwrap_or(t!("commands.status.unknown"));
    let last_run = autosubmit::last_run_text(autosubmit.last_run_at_ms);
    let mut lines = vec![
        tr!(
            "commands.status.autosubmitOn",
            interval = autosubmit.interval_minutes,
            scheduler = scheduler
        ),
        format!(
            "  {}",
            tr!("commands.autosubmit.lastRun", timestamp = last_run)
        ),
    ];
    if autosubmit.overdue {
        lines.push(format!("  {}", t!("commands.autosubmit.overdue")));
    }
    if let Some(error) = &autosubmit.last_error {
        lines.push(format!(
            "  {}",
            tr!("commands.autosubmit.lastError", error = error)
        ));
    }
    lines
}

fn build_status_report() -> Result<StatusReport> {
    let auth_token = auth::resolve_api_token();
    let auth_source = auth_token.as_ref().map(|token| match token.source {
        auth::ApiTokenSource::Environment => "env",
        auth::ApiTokenSource::StoredCredentials => "stored",
    });
    let username = auth_token.as_ref().and_then(|token| token.username.clone());
    let device_inspection = device::inspect_submit_device()?;
    let device_source = device_inspection
        .source
        .as_ref()
        .map(|source| match source {
            device::SubmitDeviceSource::Environment => "env",
            device::SubmitDeviceSource::ConfigFile => "config",
        });
    let processes = detect_status_processes();
    let query_failed = processes.is_none();
    let processes = processes.unwrap_or_default();
    let serve_pids: Vec<u32> = processes
        .iter()
        .filter(|process| process.kind == StatusProcessKind::Serve.as_str())
        .map(|process| process.pid)
        .collect();
    let autosubmit = autosubmit::status_output(
        &crate::settings::Settings::load().autosubmit,
        chrono::Utc::now().timestamp_millis(),
    );

    let mut notes = Vec::new();
    if auth_token.is_none() {
        notes.push(t!("commands.status.noteLogin").to_string());
    }
    if query_failed {
        notes.push(t!("commands.status.queryFailed").to_string());
    } else {
        notes.extend(start_service_note(
            std::env::consts::OS,
            !serve_pids.is_empty(),
            autosubmit.enabled,
        ));
    }
    if device_inspection.device.is_none() {
        notes.push(t!("commands.status.noteDeviceMetadata").to_string());
    }

    Ok(StatusReport {
        api_url: auth::get_api_base_url(),
        auth: StatusAuth {
            logged_in: auth_token.is_some(),
            source: auth_source,
            username,
            credentials_path: auth::credentials_path()?.display().to_string(),
        },
        device: StatusDevice {
            configured: device_inspection.device.is_some(),
            id: device_inspection.device.as_ref().map(|d| d.id.clone()),
            name: device_inspection
                .device
                .as_ref()
                .and_then(|d| d.name.clone()),
            source: device_source,
            path: device_inspection.path.display().to_string(),
        },
        paths: StatusPaths {
            config_dir: paths::get_config_dir().display().to_string(),
            cache_dir: paths::get_cache_dir().display().to_string(),
        },
        service: StatusService {
            serve_running: !serve_pids.is_empty(),
            serve_pids,
            interval_minutes: resolve_serve_interval_minutes(None),
        },
        autosubmit,
        processes,
        notes,
    })
}

pub fn run(json: bool) -> Result<()> {
    use colored::{Color, Colorize};

    let report = build_status_report()?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("\n  {}\n", t!("commands.status.title").cyan());

    if report.auth.logged_in {
        let source = report.auth.source.unwrap_or(t!("commands.status.unknown"));
        let user = report
            .auth
            .username
            .as_deref()
            .unwrap_or(t!("commands.status.unknownUser"));
        println!(
            "{}",
            tr!("commands.status.authLoggedIn", user = user, source = source).green()
        );
    } else {
        println!("{}", t!("commands.status.authLoggedOut").yellow());
    }
    println!(
        "{}",
        tr!("commands.status.api", url = report.api_url).bright_black()
    );

    if report.device.configured {
        let id = report
            .device
            .id
            .as_deref()
            .unwrap_or(t!("commands.status.unknown"));
        let source = report
            .device
            .source
            .unwrap_or(t!("commands.status.unknown"));
        match report.device.name.as_deref() {
            Some(name) => println!(
                "{}",
                tr!(
                    "commands.status.deviceWithName",
                    name = name,
                    id = id,
                    source = source
                )
                .green()
            ),
            None => println!(
                "{}",
                tr!("commands.status.device", id = id, source = source).green()
            ),
        }
    } else {
        println!("{}", t!("commands.status.deviceNotInitialized").yellow());
    }

    if report.service.serve_running {
        let pids = report
            .service
            .serve_pids
            .iter()
            .map(|pid| pid.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "{}",
            tr!(
                "commands.status.serviceRunning",
                pids = pids,
                interval = report.service.interval_minutes
            )
            .green()
        );
    } else {
        println!(
            "{}",
            tr!(
                "commands.status.serviceNotDetected",
                interval = report.service.interval_minutes
            )
            .yellow()
        );
    }

    let autosubmit_color = if !report.autosubmit.enabled {
        Color::BrightBlack
    } else if report.autosubmit.overdue || report.autosubmit.last_error.is_some() {
        Color::Yellow
    } else {
        Color::Green
    };
    for line in autosubmit_lines(&report.autosubmit) {
        println!("{}", line.color(autosubmit_color));
    }

    println!(
        "{}",
        tr!("commands.status.config", path = report.paths.config_dir).bright_black()
    );
    println!(
        "{}",
        tr!("commands.status.cache", path = report.paths.cache_dir).bright_black()
    );
    println!(
        "{}",
        tr!(
            "commands.status.credentials",
            path = report.auth.credentials_path
        )
        .bright_black()
    );
    println!(
        "{}",
        tr!("commands.status.deviceFile", path = report.device.path).bright_black()
    );

    if !report.notes.is_empty() {
        println!();
        println!("{}", t!("commands.status.notes").white());
        for note in report.notes {
            println!(
                "{}",
                tr!("commands.status.noteItem", note = note).bright_black()
            );
        }
    }
    println!();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{set_lang, Lang};
    use crate::settings::AutosubmitSettings;
    use serial_test::serial;

    const LAST_RUN_MS: i64 = 1_700_000_000_000;

    /// On, failing, and one millisecond past two 45-minute intervals.
    fn overdue_autosubmit() -> autosubmit::StatusOutput {
        let settings = AutosubmitSettings {
            enabled: true,
            interval_minutes: 45,
            scheduler: Some("windows-task-scheduler".to_string()),
            last_run_at_ms: Some(LAST_RUN_MS),
            last_error: Some("upload refused".to_string()),
            ..AutosubmitSettings::default()
        };
        autosubmit::status_output(&settings, LAST_RUN_MS + 2 * 45 * 60_000 + 1)
    }

    // Tests that read translated text are serial: others switch the language
    // under the same lock.
    #[test]
    #[serial]
    fn start_note_names_the_platform_command_only_when_nothing_submits() {
        for (os, command) in [
            ("macos", "brew services start tokens"),
            ("linux", "systemctl --user enable --now tokens"),
            ("windows", "tokens autosubmit enable --interval 30m"),
        ] {
            assert_eq!(
                start_service_note(os, false, false),
                Some(format!("Start background submission with `{command}`.")),
                "{os}"
            );
            for (serve, autosubmit) in [(true, false), (false, true), (true, true)] {
                assert_eq!(
                    start_service_note(os, serve, autosubmit),
                    None,
                    "{os}, serve {serve}, autosubmit {autosubmit}"
                );
            }
        }
    }

    #[test]
    #[serial]
    fn autosubmit_text_says_off_or_how_it_is_going() {
        let off = autosubmit::status_output(&AutosubmitSettings::default(), LAST_RUN_MS);
        assert_eq!(autosubmit_lines(&off), ["  Autosubmit: off"]);

        let never_run = AutosubmitSettings {
            enabled: true,
            interval_minutes: 120,
            scheduler: Some("systemd".to_string()),
            ..AutosubmitSettings::default()
        };
        assert_eq!(
            autosubmit_lines(&autosubmit::status_output(&never_run, LAST_RUN_MS)),
            [
                "  Autosubmit: on (every 120 min via systemd)",
                "    Last successful run: never",
            ]
        );

        assert_eq!(
            autosubmit_lines(&overdue_autosubmit()),
            [
                "  Autosubmit: on (every 45 min via windows-task-scheduler)",
                "    Last successful run: 2023-11-14T22:13:20+00:00",
                "    Overdue: the last successful run is more than two intervals old.",
                "    Last error: upload refused",
            ]
        );
    }

    #[test]
    #[serial]
    fn every_language_keeps_the_values() {
        let texts = [Lang::En, Lang::ZhCn, Lang::Ja].map(|lang| {
            set_lang(lang);
            let mut lines = autosubmit_lines(&overdue_autosubmit());
            lines.extend(start_service_note("windows", false, false));
            lines.join("\n")
        });
        set_lang(Lang::En);

        for text in texts {
            for value in [
                "45",
                "windows-task-scheduler",
                "2023-11-14T22:13:20+00:00",
                "upload refused",
                "`tokens autosubmit enable --interval 30m`",
            ] {
                assert!(text.contains(value), "{value} is missing from:\n{text}");
            }
        }
    }

    #[test]
    fn slow_process_query_returns_without_waiting_for_completion() {
        #[cfg(windows)]
        let mut command = Command::new("powershell.exe");
        #[cfg(windows)]
        command.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 10"]);
        #[cfg(not(windows))]
        let mut command = Command::new("sleep");
        #[cfg(not(windows))]
        command.arg("10");
        let start = std::time::Instant::now();
        assert!(process_output(&mut command, Duration::from_millis(100)).is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn windows_query_lists_several_processes_as_an_array() {
        let output = r#"[{"ProcessId":4120,"CommandLine":"\"C:\\npm\\tokens.exe\" autosubmit run"},{"ProcessId":5236,"CommandLine":"\"C:\\npm\\tokens.exe\" serve"},{"ProcessId":6001,"CommandLine":null},{"ProcessId":7344,"CommandLine":"C:\\npm\\tokens.exe serve --interval 45"}]"#;
        let pids: Vec<u32> = parse_windows_status_processes(output)
            .iter()
            .map(|process| process.pid)
            .collect();
        assert_eq!(pids, [5236, 7344]);
    }

    #[test]
    fn windows_query_lists_one_process_as_an_object() {
        let output = "{\"ProcessId\":5236,\"CommandLine\":\"\\\"C:\\\\Program Files\\\\nodejs\\\\tokens.exe\\\" serve\"}\r\n";
        assert_eq!(
            parse_windows_status_processes(output),
            [StatusProcess {
                pid: 5236,
                kind: "serve",
                command: r#""C:\Program Files\nodejs\tokens.exe" serve"#.to_string(),
            }]
        );
    }

    #[test]
    fn windows_query_finds_nothing_in_empty_or_unreadable_output() {
        for output in ["", "\r\n", "null", "Get-CimInstance : Access denied"] {
            assert_eq!(parse_windows_status_processes(output), [], "{output:?}");
        }
    }

    #[test]
    fn windows_serve_is_the_subcommand_not_any_word() {
        for command in [
            r#""C:\Program Files\nodejs\tokens.exe" serve"#,
            r"C:\npm\tokens.exe serve --interval 45",
            // What cmd.exe passes on when the user types `tokens serve`.
            "tokens  serve",
            r#""C:\npm\tokens.exe" --lang ja serve"#,
            r#""C:\npm\tokens.exe" --lang=ja serve"#,
        ] {
            assert!(is_windows_serve_command(command), "{command}");
        }
        for command in [
            r#""C:\npm\tokens.exe" autosubmit run"#,
            r#""C:\my serve tools\tokens.exe" autosubmit run"#,
            r#""C:\npm\tokens.exe" headless codex exec "please serve this page""#,
            r#""C:\npm\tokens.exe" --lang serve status"#,
            r#""C:\npm\tokens.exe""#,
            "",
        ] {
            assert!(!is_windows_serve_command(command), "{command}");
        }
    }

    #[test]
    #[serial]
    fn report_reads_autosubmit_from_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"autosubmit":{"enabled":true,"intervalMinutes":30,"lastRunAtMs":0}}"#,
        )
        .unwrap();
        let previous = std::env::var_os("TOKENS_CONFIG_DIR");
        unsafe { std::env::set_var("TOKENS_CONFIG_DIR", dir.path()) };
        let report = build_status_report();
        match previous {
            Some(value) => unsafe { std::env::set_var("TOKENS_CONFIG_DIR", value) },
            None => unsafe { std::env::remove_var("TOKENS_CONFIG_DIR") },
        }

        let report = serde_json::to_value(report.unwrap()).unwrap();
        assert_eq!(report["autosubmit"]["enabled"], true);
        assert_eq!(report["autosubmit"]["overdue"], true);
        let notes = report["notes"].to_string();
        assert!(!notes.contains("Start background submission"), "{notes}");
    }
}
