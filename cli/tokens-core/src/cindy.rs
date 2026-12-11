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
    let home = Path::new(home_dir);
    let app_data =
        PathBuf::from(PathRoot::AppData.resolve_with_env_strategy(home_dir, use_env_roots));
    let user_data: Vec<PathBuf> = USER_DATA_DIRS
        .iter()
        .map(|dir| app_data.join(dir))
        .collect();
    let mut paths = Vec::new();

    if enabled.contains(&ClientId::Claude) {
        for config_dir in child_dirs(home, |name| is_account_dir(name, ".claude-")) {
            for subdir in ["projects", "transcripts"] {
                paths.push((ClientId::Claude, config_dir.join(subdir)));
            }
        }
    }

    if enabled.contains(&ClientId::Codex) {
        let mut codex_homes = child_dirs(home, |name| is_account_dir(name, ".codex-"));
        for dir in &user_data {
            codex_homes.push(dir.join("codex-home"));
            for owner in child_dirs(&dir.join("codex-accounts"), |_| true) {
                codex_homes.extend(child_dirs(&owner, |_| true));
            }
        }
        for codex_home in codex_homes {
            for subdir in ["sessions", "archived_sessions"] {
                paths.push((ClientId::Codex, codex_home.join(subdir)));
            }
        }
    }

    if enabled.contains(&ClientId::Pi) {
        for dir in &user_data {
            paths.push((ClientId::Pi, dir.join("pi-agent-home").join("sessions")));
        }
    }

    paths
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::scan_all_clients_with_env_strategy;
    use tempfile::TempDir;

    fn session(path: &Path) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}\n").unwrap();
        path.to_path_buf()
    }

    fn app_data(home: &Path) -> PathBuf {
        PathBuf::from(PathRoot::AppData.resolve_with_env_strategy(home.to_str().unwrap(), false))
    }

    #[test]
    fn cindy_scan_discovers_account_and_app_homes_with_native_clients() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let global = app_data(home).join("CindyGlobal");
        let cn = app_data(home).join("Cindy");
        let account = home.join(".claude-cindy-a11525958c26-4e369939-768c-4b82-b11d-da99f2565224");
        let project = session(&account.join("projects/C--work/main.jsonl"));
        let subagent = session(&account.join("projects/C--work/main/subagents/agent-a1.jsonl"));
        let codex_account =
            home.join(".codex-cindy-a11525958c26-1b242304-782e-4ae2-be8c-def92b66011b");
        let account_rollout = session(&codex_account.join("sessions/2026/12/09/rollout-a.jsonl"));
        let app_rollout = session(&global.join("codex-home/sessions/2026/12/03/rollout-b.jsonl"));
        let archived = session(&global.join("codex-home/archived_sessions/rollout-c.jsonl"));
        let legacy =
            session(&cn.join("codex-accounts/0f1e/work/sessions/2026/01/01/rollout-d.jsonl"));
        let pi =
            session(&global.join("pi-agent-home/sessions/2026-12-09T00-19-55-657Z_01a2.jsonl"));
        // Sibling stores that are not transcripts, and lookalike dirs, must stay unscanned.
        session(&home.join(".claude-other/projects/C--work/other.jsonl"));
        session(&global.join("logs/sessions/app.jsonl"));
        session(&global.join("pi-agent-home/run-tmp/run.jsonl"));
        session(&home.join(".claude-cindy-backup/projects/C--work/copy.jsonl"));
        session(&home.join(".codex-cindy-backup/sessions/rollout-e.jsonl"));
        session(&home.join(
            ".claude-cindy-0123456789aé-0000000-0000-0000-0000-000000000000/projects/p/x.jsonl",
        ));
        std::fs::write(
            home.join(".claude-cindy-a11525958c26-00000000-0000-0000-0000-000000000000"),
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
        assert_eq!(result.get(ClientId::Pi), &[pi]);
    }

    #[test]
    fn cindy_scan_respects_requested_clients() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let global = app_data(home).join("CindyGlobal");
        let project = session(&home.join(
            ".claude-cindy-a11525958c26-4e369939-768c-4b82-b11d-da99f2565224/projects/p/main.jsonl",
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
    fn cindy_account_dirs_require_the_full_account_id() {
        let id = "cindy-a11525958c26-4e369939-768c-4b82-b11d-da99f2565224";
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
            ".claude-cindy-a11525958c26-4e369939-768c-4b82-b11d-da99f256522é",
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
