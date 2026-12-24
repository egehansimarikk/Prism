//! Host-system integration.

pub mod activation;
pub mod clipboard;
pub mod desktop;
pub mod favicons;
pub mod file_drag;
pub mod notifications;
pub mod polkit;
pub mod tab_icons;
pub mod updater;
pub mod weather;

use std::path::Path;

/// A plain HTTP client for the New Tab page's small fetches (weather, favicons).
pub(crate) fn plain_client(timeout: std::time::Duration) -> anyhow::Result<reqwest::Client> {
    use anyhow::Context as _;
    reqwest::Client::builder()
        .user_agent(concat!("Prism/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .context("failed to build HTTP client")
}

/// True when running inside a Flatpak sandbox.
pub fn in_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

/// Open a URL with the desktop's default handler (`mailto:`, `magnet:` …).
pub fn open_external(url: &str) {
    let opener = if in_flatpak() { "flatpak-spawn" } else { "xdg-open" };
    let mut cmd = std::process::Command::new(opener);
    if in_flatpak() {
        cmd.args(["--host", "xdg-open"]);
    }
    if let Err(err) = cmd
        .arg(url)
        .env_remove("CHROME_DESKTOP")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        eprintln!("prism: could not open {url}: {err}");
    }
}
