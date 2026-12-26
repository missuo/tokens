//! Discover native Claude Code, Codex and pi transcripts kept in Cindy's own data directories.

use crate::clients::{ClientId, PathRoot};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const USER_DATA_DIRS: [&str; 2] = ["Cindy", "CindyGlobal"];

pub(crate) fn discover_scan_paths(
    home_dir: &str,
    enabled: &HashSet<ClientId>,
    use_env_roots: bool,
) -> Vec<(ClientId, PathBuf)> {
    if ![ClientId::Claude, ClientId::Codex, ClientId::Pi]
        .iter()
        .any(|client| enabled.contains(client))
    {
        return Vec::new();
    }
    let mut paths = Vec::new();

    if enabled.contains(&ClientId::Claude) {
        for config_dir in agent_homes(ClientId::Claude, home_dir, use_env_roots) {
            for subdir in ["projects", "transcripts"] {
                paths.push((ClientId::Claude, config_dir.join(subdir)));
            }
        }
    }

    if enabled.contains(&ClientId::Codex) {
        for codex_home in agent_homes(ClientId::Codex, home_dir, use_env_roots) {
            for subdir in ["sessions", "archived_sessions"] {
                paths.push((ClientId::Codex, codex_home.join(subdir)));
            }
        }
    }

    if enabled.contains(&ClientId::Pi) {
        for dir in user_data_dirs(home_dir, use_env_roots) {
            let pi_home = dir.join("pi-agent-home");
            paths.push((ClientId::Pi, pi_home.join("sessions")));
            for run in grandchild_dirs(&pi_home.join("runtime").join("pi-subagent-runs")) {
                paths.push((ClientId::Pi, run.join("sessions")));
            }
        }
    }

    paths
}

/// Whether `CLAUDE_CONFIG_DIR` or `CODEX_HOME` names a home that [`discover_scan_paths`] adds.
///
/// Cindy sets these for the agents it runs, and a scan started by such an agent inherits them.
/// A home that is discovered anyway must not replace `~/.claude` or `~/.codex`.
pub(crate) fn env_names_agent_home(client_id: ClientId, home_dir: &str) -> bool {
    let PathRoot::EnvVar { var, .. } = client_id.data().root else {
        return false;
    };
    let Some(named) = std::env::var_os(var) else {
        return false;
    };
    // One folder has several spellings on Windows; see `clients::same_windows_dir`.
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let named = canonical(Path::new(&named));
    agent_homes(client_id, home_dir, true)
        .iter()
        .any(|home| canonical(home) == named)
}

/// The Claude or Codex homes Cindy runs agents in, in scan order.
fn agent_homes(client_id: ClientId, home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let home = Path::new(home_dir);
    match client_id {
        ClientId::Claude => child_dirs(home, |name| is_account_dir(name, ".claude-")),
        ClientId::Codex => {
            let mut homes = child_dirs(home, |name| is_account_dir(name, ".codex-"));
            for dir in user_data_dirs(home_dir, use_env_roots) {
                homes.push(dir.join("codex-home"));
                homes.extend(grandchild_dirs(&dir.join("codex-accounts")));
            }
            homes
        }
        _ => Vec::new(),
    }
}

fn user_data_dirs(home_dir: &str, use_env_roots: bool) -> [PathBuf; 2] {
    let app_data =
        PathBuf::from(PathRoot::AppData.resolve_with_env_strategy(home_dir, use_env_roots));
    USER_DATA_DIRS.map(|dir| app_data.join(dir))
}

// Cindy account ids are `cindy-<12 hex>-<36 chars of hex or '-'>` (subscription-accounts/store.ts).
fn is_account_dir(name: &str, cli_prefix: &str) -> bool {
    let Some(id) = name
        .strip_prefix(cli_prefix)
        .and_then(|rest| rest.strip_prefix("cindy-"))
    else {
        return false;
    };
    let id = id.as_bytes();
    let is_hex = |byte: &u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte);
    id.len() == 49
        && id[..12].iter().all(is_hex)
        && id[12] == b'-'
        && id[13..].iter().all(|byte| is_hex(byte) || *byte == b'-')
}

fn child_dirs(parent: &Path, accept: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| accept(&entry.file_name().to_string_lossy()))
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.path())
        .collect();
    dirs.sort_unstable();
    dirs
}

fn grandchild_dirs(parent: &Path) -> Vec<PathBuf> {
    child_dirs(parent, |_| true)
        .iter()
        .flat_map(|dir| child_dirs(dir, |_| true))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::test_env::EnvGuard;
    use crate::scanner::{scan_all_clients, scan_all_clients_with_env_strategy};
    use serial_test::serial;
    use tempfile::TempDir;

    const ACCOUNT_ID: &str = "cindy-0123456789ab-11111111-2222-4333-8444-555555555554";

    fn session(path: &Path) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}\n").unwrap();
        path.to_path_buf()
    }

    fn app_data(home: &Path) -> PathBuf {
        PathBuf::from(PathRoot::AppData.resolve_with_env_strategy(home.to_str().unwrap(), false))
    }

    /// Make `home` the user's home on every platform, with no other scan variable set.
    fn env_for(home: &Path) -> EnvGuard {
        let vars = [
            "HOME",
            "XDG_CONFIG_HOME",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "PASEO_HOME",
            "LODY_DATA_DIR",
            "TOKENS_EXTRA_DIRS",
            "TOKENS_HEADLESS_DIR",
        ];
        let mut env = EnvGuard::capture(&vars);
        for var in vars {
            env.remove(var);
        }
        env.set("HOME", home);
        env
    }

    fn scan(home: &Path, client_id: ClientId) -> Vec<PathBuf> {
        let clients = [client_id.as_str().to_string()];
        scan_all_clients(home.to_str().unwrap(), &clients)
            .get(client_id)
            .clone()
    }

    /// Ways a variable can name `dir`.
    fn spellings(dir: &Path) -> Vec<String> {
        let dir = dir.to_str().unwrap();
        let mut spellings = vec![
            dir.to_string(),
            format!("{dir}{}", std::path::MAIN_SEPARATOR),
        ];
        if cfg!(windows) {
            spellings.push(dir.to_ascii_uppercase());
        }
        spellings
    }

    #[test]
    fn cindy_scan_discovers_account_and_app_homes_with_native_clients() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let global = app_data(home).join("CindyGlobal");
        let cn = app_data(home).join("Cindy");
        let account = home.join(".claude-cindy-0123456789ab-11111111-2222-4333-8444-555555555554");
        let project = session(&account.join("projects/C--work/main.jsonl"));
        let subagent = session(&account.join("projects/C--work/main/subagents/agent-a1.jsonl"));
        let codex_account =
            home.join(".codex-cindy-0123456789ab-22222222-3333-4444-8555-666666666666");
        let account_rollout = session(&codex_account.join("sessions/2026/12/09/rollout-a.jsonl"));
        let app_rollout = session(&global.join("codex-home/sessions/2026/12/03/rollout-b.jsonl"));
        let archived = session(&global.join("codex-home/archived_sessions/rollout-c.jsonl"));
        let legacy =
            session(&cn.join("codex-accounts/0f1e/work/sessions/2026/01/01/rollout-d.jsonl"));
        let pi =
            session(&global.join("pi-agent-home/sessions/2026-12-09T00-19-55-657Z_01a2.jsonl"));
        let pi_run = "pi-agent-home/runtime/pi-subagent-runs/aaaa1111/bbbb2222";
        let pi_subagent = session(
            &global
                .join(pi_run)
                .join("sessions/2026-12-11T10-00-00-000Z_bbbb2222-1.jsonl"),
        );
        let cn_pi_subagent = session(
            &cn.join(pi_run)
                .join("sessions/2026-12-20T03-00-00-000Z_bbbb2222-1.jsonl"),
        );
        // Sibling stores that are not transcripts, and lookalike dirs, must stay unscanned.
        session(&home.join(".claude-other/projects/C--work/other.jsonl"));
        session(&global.join("logs/sessions/app.jsonl"));
        session(&global.join("pi-agent-home/run-tmp/run.jsonl"));
        session(&global.join(pi_run).join("transcript.jsonl"));
        session(&home.join(".claude-cindy-backup/projects/C--work/copy.jsonl"));
        session(&home.join(".codex-cindy-backup/sessions/rollout-e.jsonl"));
        session(&home.join(
            ".claude-cindy-0123456789aé-0000000-0000-0000-0000-000000000000/projects/p/x.jsonl",
        ));
        std::fs::write(
            home.join(".claude-cindy-0123456789ab-00000000-0000-0000-0000-000000000000"),
            "",
        )
        .unwrap();

        let result = scan_all_clients_with_env_strategy(home.to_str().unwrap(), &[], false);
        let claude: HashSet<_> = result.get(ClientId::Claude).iter().cloned().collect();
        assert_eq!(claude, HashSet::from([project, subagent]));
        let codex: HashSet<_> = result.get(ClientId::Codex).iter().cloned().collect();
        assert_eq!(
            codex,
            HashSet::from([account_rollout, app_rollout, archived, legacy])
        );
        assert_eq!(result.get(ClientId::Pi), &[cn_pi_subagent, pi, pi_subagent]);
    }

    #[test]
    fn cindy_scan_respects_requested_clients() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let global = app_data(home).join("CindyGlobal");
        let project = session(&home.join(
            ".claude-cindy-0123456789ab-11111111-2222-4333-8444-555555555554/projects/p/main.jsonl",
        ));
        session(&global.join("codex-home/sessions/rollout.jsonl"));
        session(&global.join("pi-agent-home/sessions/s.jsonl"));

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Claude), &[project]);
        assert!(result.get(ClientId::Codex).is_empty());
        assert!(result.get(ClientId::Pi).is_empty());
        assert!(discover_scan_paths(
            home.to_str().unwrap(),
            &HashSet::from([ClientId::Gemini]),
            false
        )
        .is_empty());
    }

    #[test]
    #[serial]
    fn claude_config_dir_naming_a_cindy_home_changes_nothing() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let mut env = env_for(home);
        let account = home.join(format!(".claude-{ACCOUNT_ID}"));
        let expected = [
            home.join(".claude/projects/p/a.jsonl"),
            account.join("projects/p/b.jsonl"),
            account.join("transcripts/ses_c.jsonl"),
            home.join(".claude/transcripts/ses_d.jsonl"),
        ]
        .map(|path| session(&path));

        assert_eq!(scan(home, ClientId::Claude), expected);
        for named in spellings(&account) {
            env.set("CLAUDE_CONFIG_DIR", &named);
            assert_eq!(scan(home, ClientId::Claude), expected, "{named}");
        }
    }

    #[test]
    #[serial]
    fn codex_home_naming_a_cindy_home_changes_nothing() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let mut env = env_for(home);
        let cindy_homes = [
            home.join(format!(".codex-{ACCOUNT_ID}")),
            app_data(home).join("Cindy/codex-home"),
            app_data(home).join("CindyGlobal/codex-home"),
            app_data(home).join("CindyGlobal/codex-accounts/0f1e/work"),
        ];
        let expected: Vec<PathBuf> = std::iter::once(&home.join(".codex"))
            .chain(&cindy_homes)
            .flat_map(|codex_home| {
                ["sessions/a.jsonl", "archived_sessions/b.jsonl"]
                    .map(|rollout| session(&codex_home.join(rollout)))
            })
            .collect();

        assert_eq!(scan(home, ClientId::Codex), expected);
        for named in cindy_homes.iter().flat_map(|dir| spellings(dir)) {
            env.set("CODEX_HOME", &named);
            assert_eq!(scan(home, ClientId::Codex), expected, "{named}");
        }
    }

    #[test]
    #[serial]
    fn env_homes_cindy_does_not_scan_replace_the_default() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        session(&home.join(".claude/projects/p/a.jsonl"));
        session(&home.join(".codex/sessions/a.jsonl"));
        for (client_id, var, named, transcript) in [
            (
                ClientId::Claude,
                "CLAUDE_CONFIG_DIR",
                home.join(".claude-cindy-backup"),
                "projects/p/b.jsonl",
            ),
            // Scanned as a Codex home only, so its Claude transcripts would be lost.
            (
                ClientId::Claude,
                "CLAUDE_CONFIG_DIR",
                app_data(home).join("Cindy/codex-home"),
                "projects/p/b.jsonl",
            ),
            (
                ClientId::Codex,
                "CODEX_HOME",
                home.join(".codex-cindy-backup"),
                "sessions/b.jsonl",
            ),
        ] {
            let mut env = env_for(home);
            let only = session(&named.join(transcript));
            env.set(var, &named);
            assert_eq!(scan(home, client_id), [only]);
        }

        // Cindy lists this account for `home`, but not for the home that is scanned.
        let scanned = TempDir::new().unwrap();
        session(&scanned.path().join(".claude/projects/p/a.jsonl"));
        let account = home.join(format!(".claude-{ACCOUNT_ID}"));
        let only = session(&account.join("projects/p/b.jsonl"));
        let mut env = env_for(home);
        env.set("CLAUDE_CONFIG_DIR", &account);
        assert_eq!(scan(scanned.path(), ClientId::Claude), [only]);
    }

    #[test]
    #[serial]
    fn openclaw_scan_reads_the_default_and_the_cindy_codex_home() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let mut env = env_for(home);
        let cindy_home = app_data(home).join("CindyGlobal/codex-home");
        let native = session(&home.join(".codex/sessions/a.jsonl"));
        let cindy = session(&cindy_home.join("sessions/b.jsonl"));
        let archived = session(&cindy_home.join("archived_sessions/c.jsonl"));

        // Codex homes are only lookup inputs here, so Cindy's are not discovered.
        env.set("CODEX_HOME", &cindy_home);
        let result = scan_all_clients(home.to_str().unwrap(), &["openclaw".to_string()]);
        assert_eq!(result.get(ClientId::Codex), &[native, cindy, archived]);
    }

    #[test]
    fn cindy_account_dirs_require_the_full_account_id() {
        let id = "cindy-0123456789ab-11111111-2222-4333-8444-555555555554";
        assert!(is_account_dir(&format!(".claude-{id}"), ".claude-"));
        assert!(is_account_dir(&format!(".codex-{id}"), ".codex-"));
        assert!(!is_account_dir(&format!(".codex-{id}"), ".claude-"));
        assert!(!is_account_dir(".claude-cindy-backup", ".claude-"));
        assert!(!is_account_dir(&format!(".claude-{id}-old"), ".claude-"));
        assert!(!is_account_dir(
            &format!(".claude-{}", id.to_uppercase()),
            ".claude-"
        ));
        assert!(!is_account_dir(
            ".claude-cindy-0123456789ab-11111111-2222-4333-8444-55555555555é",
            ".claude-"
        ));
        assert!(!is_account_dir(
            ".claude-cindy-0123456789aé-0000000-0000-0000-0000-000000000000",
            ".claude-"
        ));
    }

    #[test]
    fn cindy_missing_data_dirs_are_nonfatal() {
        let dir = TempDir::new().unwrap();
        let enabled = HashSet::from([ClientId::Claude, ClientId::Codex, ClientId::Pi]);
        let paths = discover_scan_paths(dir.path().to_str().unwrap(), &enabled, false);
        assert!(paths.iter().all(|(client, _)| *client != ClientId::Claude));
        assert!(paths.iter().all(|(_, path)| !path.exists()));
    }
}
