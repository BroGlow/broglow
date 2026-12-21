//! Unobtrusive app update check. One request to GitHub's latest-release
//! redirect through the system curl (as usage.rs does), once after startup
//! when allowed and on request from Settings. Failures are silent: the next
//! start or click tries again. Nothing is sent about the user or machine.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

pub const RELEASES_LATEST: &str = "https://github.com/BroGlow/broglow/releases/latest";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// A published release: its tag and page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Latest {
    pub version: String,
    pub url: String,
}

/// Ask GitHub where `releases/latest` redirects; the tag is the version.
pub fn check() -> Result<Latest> {
    let mut cmd = Command::new("curl");
    cmd.args([
        "-sI",
        "--max-time",
        "5",
        "-o",
        if cfg!(windows) { "NUL" } else { "/dev/null" },
        "-w",
        "%{redirect_url}",
        RELEASES_LATEST,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    crate::spawn::configure_detached(&mut cmd);
    let out = cmd.output().context("Running curl")?;
    anyhow::ensure!(out.status.success(), "curl exited with {}", out.status);
    latest_from_redirect(std::str::from_utf8(&out.stdout)?.trim())
        .context("GitHub did not redirect to a release tag")
}

fn latest_from_redirect(url: &str) -> Option<Latest> {
    let tag = url
        .strip_prefix("https://github.com/")?
        .rsplit_once("/releases/tag/v")?
        .1;
    parse_version(tag)?;
    Some(Latest {
        version: tag.to_string(),
        url: url.to_string(),
    })
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.split('.').map(|part| part.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// True when `latest` is a newer release than this binary.
pub fn newer(latest: &str) -> bool {
    match (parse_version(latest), parse_version(CURRENT)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

/// Homebrew's broglow keg link, when this Mac installed BroGlow through it.
pub fn homebrew() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    ["/opt/homebrew", "/usr/local"]
        .iter()
        .map(Path::new)
        .find(|prefix| prefix.join("opt/broglow/bin/broglow").is_file())
        .map(|prefix| prefix.join("bin/brew"))
}

/// Run on a worker thread. A successful install normally restarts this tray
/// before we return, but a failed one needs to report back to Settings.
pub fn upgrade_with_homebrew() -> Result<()> {
    let brew =
        homebrew().context("Homebrew installation not found. Download the release instead.")?;
    let dir = crate::config::data_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("Cannot create {}", dir.display()))?;
    run_homebrew_upgrade(&brew, &dir.join("update.log"))
}

fn run_homebrew_upgrade(brew: &Path, log: &Path) -> Result<()> {
    // One handle, cloned: separate descriptors keep separate offsets, so
    // stdout would overwrite what stderr already appended.
    let file =
        std::fs::File::create(log).with_context(|| format!("Cannot write {}", log.display()))?;
    // Explicitly refresh the tap: upgrade alone can use yesterday's formula.
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(r#""$1" update --quiet && "$1" upgrade broglow && "$2" install"#)
        .arg("broglow-update")
        .arg(brew)
        .arg(brew.with_file_name("broglow"))
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let status = cmd.status().context("Running the Homebrew upgrade")?;
    anyhow::ensure!(
        status.success(),
        "Update failed ({status}). See {}.",
        log.display()
    );
    Ok(())
}

/// Open a web page in the default browser.
pub fn open_url(url: &str) -> Result<()> {
    anyhow::ensure!(url.starts_with("https://github.com/"), "Unexpected URL");
    let mut cmd = if cfg!(target_os = "macos") {
        let mut cmd = Command::new("open");
        cmd.arg(url);
        cmd
    } else if cfg!(windows) {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        cmd
    } else {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(url);
        cmd
    };
    crate::spawn::configure_detached(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Opening the browser")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn homebrew_upgrade_reports_failed_install_and_can_retry() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let brew = dir.path().join("brew");
        let bin = dir.path().join("broglow");
        let log = dir.path().join("update.log");
        std::fs::write(&brew, "#!/bin/sh\necho \"$@\"\n").unwrap();
        std::fs::write(&bin, "#!/bin/sh\necho \"$@ failed\" >&2\nexit 1\n").unwrap();
        for path in [&brew, &bin] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let error = run_homebrew_upgrade(&brew, &log).unwrap_err();
        assert!(error.to_string().contains("update.log"));
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "update --quiet\nupgrade broglow\ninstall failed\n"
        );

        std::fs::write(&bin, "#!/bin/sh\necho \"$@\"\n").unwrap();
        run_homebrew_upgrade(&brew, &log).unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "update --quiet\nupgrade broglow\ninstall\n"
        );
    }

    #[test]
    fn the_redirect_names_the_release() {
        let latest =
            latest_from_redirect("https://github.com/BroGlow/broglow/releases/tag/v1.2.0").unwrap();
        assert_eq!(latest.version, "1.2.0");
        assert!(latest.url.ends_with("/v1.2.0"));
        for bad in [
            "",
            "https://github.com/BroGlow/broglow/releases",
            "https://github.com/BroGlow/broglow/releases/tag/nightly",
            "https://github.com/BroGlow/broglow/releases/tag/v1.2",
            "https://evil.example/releases/tag/v9.9.9",
        ] {
            assert!(latest_from_redirect(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn only_a_higher_release_counts_as_newer() {
        let (major, minor, patch) = parse_version(CURRENT).unwrap();
        assert!(newer(&format!("{major}.{minor}.{}", patch + 1)));
        assert!(newer(&format!("{}.0.0", major + 1)));
        assert!(!newer(CURRENT));
        assert!(!newer("0.9.9"));
        assert!(!newer("not-a-version"));
    }
}
