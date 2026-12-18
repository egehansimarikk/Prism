//! Looks for a newer Prism release. Installing it is left to whatever
//! installed this one: Prism ships with the Chromium runtime, so an update is
//! a package of files, not a single binary that could replace itself.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use semver::Version;
use serde::Deserialize;

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/egehansimarikk/prism/releases/latest";
pub const RELEASES_PAGE: &str = "https://github.com/egehansimarikk/prism/releases/latest";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The executable path, without the " (deleted)" the kernel appends after a
/// package upgrade replaced the running binary.
pub fn current_exe_path() -> Option<PathBuf> {
    // From a downloaded Chromium runtime Prism runs as a copy; launchers must name the real one.
    if let Some(real) = crate::cef_engine::runtime::real_exe() {
        return Some(real);
    }
    let exe = std::env::current_exe().ok()?;
    let text = exe.to_string_lossy();
    Some(match text.strip_suffix(" (deleted)") {
        Some(clean) => PathBuf::from(clean),
        None => exe,
    })
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

fn newer(tag: &str) -> Result<Option<String>> {
    let version = Version::parse(tag.trim().trim_start_matches(['v', 'V']))
        .with_context(|| format!("release tag {tag:?} is not a version number"))?;
    Ok((version > Version::parse(CURRENT_VERSION)?).then(|| version.to_string()))
}

/// The version of a newer release, if there is one.
pub async fn check() -> Result<Option<String>> {
    let response = super::plain_client(Duration::from_secs(20))?
        .get(LATEST_RELEASE_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("could not reach GitHub")?;
    match response.status() {
        s if s.is_success() => {}
        reqwest::StatusCode::NOT_FOUND => return Ok(None),
        s => bail!("GitHub answered with status {s}"),
    }
    let release: Release = response.json().await.context("unexpected answer from GitHub")?;
    if release.draft || release.prerelease { Ok(None) } else { newer(&release.tag_name) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_higher_versions_are_newer() {
        assert_eq!(newer("v99.0.0").unwrap().as_deref(), Some("99.0.0"));
        assert_eq!(newer(CURRENT_VERSION).unwrap(), None);
        assert_eq!(newer("0.0.1").unwrap(), None);
        assert!(newer("nightly").is_err());
    }
}
