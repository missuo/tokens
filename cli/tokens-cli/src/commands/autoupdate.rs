//! Explicit, per-installation consent. No check on startup, preview or login.
use crate::{paths, t, tr};
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use fs2::FileExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::NamedTempFile;

#[derive(Subcommand)]
pub enum Action {
    #[command(about = "Review the risks and enable automatic updates")]
    Enable,
    #[command(about = "Stop future automatic updates")]
    Disable,
    #[command(about = "Show whether automatic updates are enabled")]
    Status,
}

enum Install {
    Standalone,
    Brew(PathBuf),
    Npm {
        prefix: PathBuf,
        node: PathBuf,
        npm: PathBuf,
    },
}

fn brew_prefix(exe: &Path) -> Option<&Path> {
    let cellar = exe.ancestors().find(|p| p.ends_with("Cellar/tokens"))?;
    let prefix = cellar.parent()?.parent()?;
    let stable = prefix.join("opt/tokens/bin/tokens");
    (stable.canonicalize().ok()? == exe && prefix.join("bin/brew").is_file()).then_some(prefix)
}

pub fn launch_path(exe: PathBuf) -> PathBuf {
    brew_prefix(&exe)
        .map(|p| p.join("opt/tokens/bin/tokens"))
        .unwrap_or(exe)
}

impl Install {
    fn detect(exe: &Path) -> Option<Self> {
        if let Some(prefix) = brew_prefix(exe) {
            return Some(Self::Brew(prefix.join("bin/brew")));
        }
        if let Some(modules) = exe
            .ancestors()
            .filter(|p| p.ends_with("node_modules"))
            .last()
        {
            // Never turn an npx cache, project dependency or Bun install into a global npm update.
            let (prefix, node, npm) = if cfg!(windows) {
                let prefix = dirs::config_dir()?.join("npm");
                if prefix.join("node_modules").canonicalize().ok()? != modules {
                    return None;
                }
                let root = PathBuf::from(std::env::var_os("ProgramFiles")?).join("nodejs");
                (
                    prefix,
                    root.join("node.exe"),
                    root.join("node_modules/npm/bin/npm-cli.js"),
                )
            } else {
                if !modules.ends_with("lib/node_modules") {
                    return None;
                }
                let prefix = modules.parent()?.parent()?;
                (
                    prefix.to_owned(),
                    prefix.join("bin/node"),
                    modules.join("npm/bin/npm-cli.js"),
                )
            };
            return (node.is_absolute()
                && node.is_file()
                && npm.is_file()
                && modules.join("tokens-cli/package.json").is_file())
            .then_some(Self::Npm { prefix, node, npm });
        }
        if exe.components().any(|c| c.as_os_str() == "Cellar") {
            return None;
        }
        target().map(|_| Self::Standalone)
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Standalone => "GitHub Releases (SHA-256)",
            Self::Brew(_) => "Homebrew (owo-network/brew/tokens)",
            Self::Npm { .. } => "npm (tokens-cli)",
        }
    }
}

fn consent(exe: &Path, install: &Install) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        "YES",
        launch_path(exe.to_owned()),
        install.name(),
    ))?)
}

fn lock(dir: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("autoupdate.lock"))?;
    file.try_lock_exclusive()?;
    Ok(file)
}

fn confirmed(line: &str) -> bool {
    matches!(line, "YES\n" | "YES\r\n")
}

pub fn run(action: Action) -> Result<()> {
    let dir = paths::get_config_dir();
    let file = dir.join("autoupdate.json");
    if matches!(action, Action::Disable) {
        if dir.try_exists()? {
            let _lock = lock(&dir)?;
            if file.try_exists()? {
                fs::remove_file(file)?;
            }
        }
        println!("{}", t!("cli.autoupdate.off"));
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let install = Install::detect(&exe);
    if matches!(action, Action::Status) {
        if let Some(method) = install {
            if fs::read(file).ok() == Some(consent(&exe, &method)?) {
                println!("{}", tr!("cli.autoupdate.on", method = method.name()));
                return Ok(());
            }
        }
        println!("{}", t!("cli.autoupdate.off"));
        return Ok(());
    }
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "{}",
        t!("cli.autoupdate.terminal")
    );
    let method = install
        .filter(|_| dir.is_absolute())
        .context(t!("cli.autoupdate.unsupported"))?;
    let mut stderr = io::stderr().lock();
    write!(
        stderr,
        "{}",
        tr!("cli.autoupdate.warning", method = method.name())
    )?;
    stderr.flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if !confirmed(&line) {
        println!("{}", t!("cli.autoupdate.cancel"));
        return Ok(());
    }
    fs::create_dir_all(&dir)?;
    let _lock = lock(&dir)?;
    let mut tmp = NamedTempFile::new_in(&dir)?;
    tmp.write_all(&consent(&exe, &method)?)?;
    tmp.persist(file)?;
    println!("{}", tr!("cli.autoupdate.on", method = method.name()));
    Ok(())
}

pub fn after_submit() {
    if let Err(error) = check() {
        eprintln!("{}", tr!("cli.autoupdate.failed", error = error));
    }
}

fn check() -> Result<()> {
    let dir = paths::get_config_dir();
    let file = dir.join("autoupdate.json");
    if !dir.is_absolute() || !file.is_file() {
        return Ok(());
    }
    let _lock = lock(&dir)?;
    let exe = std::env::current_exe()?;
    let Some(method) = Install::detect(&exe) else {
        return Ok(());
    };
    if fs::read(file)? != consent(&exe, &method)? {
        return Ok(());
    }
    let stamp = dir.join("autoupdate.checked");
    if let Ok(metadata) = stamp.metadata() {
        if metadata.modified()?.elapsed().unwrap_or_default() < Duration::from_secs(86400) {
            return Ok(());
        }
    }
    // Also throttle failed checks. Never truncate an existing symlink target.
    NamedTempFile::new_in(&dir)?.persist(stamp)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let launch = launch_path(exe.clone());
    if runtime.block_on(update(&exe, &method))? {
        let installed = installed_version(&launch)?;
        ensure!(
            installed > version(env!("CARGO_PKG_VERSION")).context("invalid CLI version")?,
            "{}",
            t!("cli.autoupdate.unchanged")
        );
        eprintln!("{}", tr!("cli.autoupdate.updated", method = method.name()));
        #[cfg(unix)]
        {
            let mut marker = NamedTempFile::new_in(&dir)?;
            serde_json::to_writer(&mut marker, &(launch, installed))?;
            marker.persist(dir.join("autoupdate.installed"))?;
        }
    }
    Ok(())
}

fn installed_version(exe: &Path) -> Result<[u32; 3]> {
    let output = Command::new(exe)
        .arg("--version")
        .env_remove("TOKENS_API_TOKEN")
        .output()?;
    ensure!(
        output.status.success(),
        "tokens --version: {}",
        output.status
    );
    let text = std::str::from_utf8(&output.stdout)?;
    text.trim()
        .strip_prefix("tokens ")
        .and_then(version)
        .context("invalid tokens --version")
}

// A supervised process cannot safely stop its own service and then start it
// again. exec keeps the supervisor, PID, arguments and environment intact.
#[cfg(unix)]
pub fn reload_if_updated(exe: &Path, after_submit: bool) {
    use std::os::unix::process::CommandExt;
    let marker = paths::get_config_dir().join("autoupdate.installed");
    let Some((path, installed)) = fs::read(marker)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<(PathBuf, [u32; 3])>(&bytes).ok())
    else {
        return;
    };
    if path != exe || !version(env!("CARGO_PKG_VERSION")).is_some_and(|v| installed > v) {
        return;
    }
    // Never execute a path supplied by the marker. The installation may also
    // have been rolled back since the update completed.
    let result = installed_version(exe).and_then(|actual| {
        ensure!(actual == installed, "{}", t!("cli.autoupdate.unchanged"));
        let mut cmd = Command::new(exe);
        cmd.args(std::env::args_os().skip(1))
            .env_remove("TOKENS_SERVE_RESUME_PID");
        if after_submit {
            cmd.env("TOKENS_SERVE_RESUME_PID", std::process::id().to_string());
        }
        Err::<(), _>(cmd.exec().into())
    });
    if let Err(error) = result {
        eprintln!("{}", tr!("cli.autoupdate.reloadFailed", error = error));
    }
}

fn version(s: &str) -> Option<[u32; 3]> {
    let mut parts = s.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        *number = part.parse().ok()?;
        if part != number.to_string() {
            return None;
        }
    }
    parts.next().is_none().then_some(numbers)
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

impl Release {
    fn newer_stable(&self, installed: &str) -> Option<&str> {
        let tag = self.tag_name.strip_prefix('v')?;
        (!self.draft && !self.prerelease && version(tag)? > version(installed)?).then_some(tag)
    }
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    digest: Option<String>,
}

fn target() -> Option<String> {
    let arch = std::env::consts::ARCH;
    if !matches!(arch, "x86_64" | "aarch64") {
        return None;
    }
    let suffix = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "linux" if cfg!(target_env = "musl") => "unknown-linux-musl",
        "linux" if cfg!(target_env = "gnu") => "unknown-linux-gnu",
        _ => return None,
    };
    Some(format!("{arch}-{suffix}"))
}

async fn update(exe: &Path, method: &Install) -> Result<bool> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .user_agent("tokens-cli")
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(8))
        .build()?;
    let release: Release = client
        .get("https://api.github.com/repos/missuo/tokens/releases/latest")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let Some(tag) = release.newer_stable(env!("CARGO_PKG_VERSION")) else {
        return Ok(false);
    };
    let mut cmd = match method {
        Install::Standalone => {
            let name = format!(
                "tokens-v{tag}-{}.tar.gz",
                target().context("unsupported target")?
            );
            let digest = release
                .assets
                .iter()
                .find(|a| a.name == name)
                .and_then(|a| a.digest.as_deref())
                .context("missing SHA-256")?;
            let mut response = client
                .get(format!(
                    "https://github.com/missuo/tokens/releases/download/v{tag}/{name}"
                ))
                .send()
                .await?
                .error_for_status()?;
            let mut data = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                ensure!(
                    data.len() + chunk.len() <= 128 * 1024 * 1024,
                    "oversized release"
                );
                data.extend_from_slice(&chunk);
            }
            install_archive(exe, &data, digest)?;
            return Ok(true);
        }
        Install::Brew(brew) => {
            let mut cmd = Command::new(brew);
            cmd.args(["upgrade", "owo-network/brew/tokens"]);
            cmd
        }
        Install::Npm { prefix, node, npm } => {
            let mut cmd = Command::new(node);
            cmd.arg(npm)
                .args([
                    "install",
                    "--global",
                    "--ignore-scripts",
                    "--registry=https://registry.npmjs.org/",
                    "--prefix",
                ])
                .arg(prefix)
                .arg(format!("tokens-cli@{tag}"));
            cmd
        }
    };
    let status = cmd
        .current_dir(paths::get_config_dir())
        .stdin(Stdio::null())
        .env_remove("TOKENS_API_TOKEN")
        .status()?;
    ensure!(status.success(), "{}: {status}", method.name());
    Ok(true)
}

fn install_archive(exe: &Path, data: &[u8], digest: &str) -> Result<()> {
    ensure!(
        format!("sha256:{:x}", Sha256::digest(data)) == digest,
        "SHA-256 mismatch"
    );
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data));
    let mut entries = archive.entries()?;
    let mut entry = entries.next().context("empty archive")??;
    ensure!(
        entry.path()?.as_ref() == Path::new("tokens")
            && entry.header().entry_type().is_file()
            && (1..=256 * 1024 * 1024).contains(&entry.size()),
        "unexpected release member"
    );
    let mut tmp = NamedTempFile::new_in(exe.parent().context("missing install directory")?)?;
    ensure!(
        io::copy(&mut entry, &mut tmp)? == entry.size() && entries.next().is_none(),
        "invalid archive"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file().set_permissions(fs::Permissions::from_mode(
            exe.metadata()?.permissions().mode() & 0o755,
        ))?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(exe)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_complete_confirmation_line_counts() {
        assert!(confirmed("YES\n"));
        assert!(confirmed("YES\r\n"));
        for input in [
            "", "\n", "YES", "yes\n", "Yes\n", "Y\n", "YES \n", " YES\n", "YES!\n",
        ] {
            assert!(!confirmed(input));
        }
    }

    #[test]
    fn only_newer_stable_release_tags_are_installable() {
        let mut release = Release {
            tag_name: "v27.5.10".into(),
            draft: false,
            prerelease: false,
            assets: vec![],
        };
        assert_eq!(release.newer_stable("27.5.9"), Some("27.5.10"));
        for installed in ["27.5.10", "27.6.0", "27.5.1-dev"] {
            assert_eq!(release.newer_stable(installed), None);
        }
        release.prerelease = true;
        assert_eq!(release.newer_stable("27.5.9"), None);
        release.prerelease = false;
        release.draft = true;
        assert_eq!(release.newer_stable("27.5.9"), None);
        release.draft = false;
        for tag in [
            "v28.0.0-rc1",
            "28.0.0",
            "v28.0.0/other",
            "v28.0.00",
            "v28.0.0.1",
        ] {
            release.tag_name = tag.into();
            assert_eq!(release.newer_stable("27.5.9"), None);
        }
    }

    #[test]
    fn replace_only_after_digest_and_member_checks() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("tokens");
        fs::write(&exe, b"old").unwrap();
        for (members, valid_digest, expected) in [
            (vec!["tokens"], false, false),
            (vec!["other"], true, false),
            (vec!["tokens", "extra"], true, false),
            (vec!["tokens"], true, true),
        ] {
            let gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
            let mut tar = tar::Builder::new(gzip);
            for name in members {
                let mut header = tar::Header::new_gnu();
                header.set_size(3);
                tar.append_data(&mut header, name, &b"new"[..]).unwrap();
            }
            let data = tar.into_inner().unwrap().finish().unwrap();
            let digest = if valid_digest {
                format!("sha256:{:x}", Sha256::digest(&data))
            } else {
                "sha256:bad".into()
            };
            assert_eq!(install_archive(&exe, &data, &digest).is_ok(), expected);
            assert_eq!(
                fs::read(&exe).unwrap(),
                if expected { b"new" } else { b"old" }
            );
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }
}
