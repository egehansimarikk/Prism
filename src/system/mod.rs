//! Host-system integration: dependency scanning/installation and self-updating.

pub mod deps;
pub mod desktop;
pub mod favicons;
pub mod updater;
pub mod weather;

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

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

/// Locate an executable on `PATH`, like `which(1)`.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

pub fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// True when the filesystem holding `path` is mounted read-only (`ST_RDONLY`).
pub fn is_read_only_mount(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid NUL-terminated string and `stat` is a properly sized out-parameter.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    rc == 0 && (stat.f_flag & libc::ST_RDONLY) != 0
}

/// True when the current user may create files inside `dir`.
pub fn dir_is_writable(dir: &Path) -> bool {
    let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: valid NUL-terminated path.
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

/// True when running inside a Flatpak sandbox.
pub fn in_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

/// Parsed subset of `/etc/os-release`.
#[derive(Debug, Clone, Default)]
pub struct OsRelease {
    pub id: String,
    pub id_like: Vec<String>,
    pub pretty_name: String,
}

impl OsRelease {
    pub fn load() -> Self {
        let text = std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .unwrap_or_default();
        let mut out = OsRelease::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim().trim_matches('"').trim_matches('\'').to_string();
            match key.trim() {
                "ID" => out.id = value,
                "ID_LIKE" => out.id_like = value.split_whitespace().map(str::to_string).collect(),
                "PRETTY_NAME" => out.pretty_name = value,
                _ => {}
            }
        }
        if out.pretty_name.is_empty() {
            out.pretty_name = if out.id.is_empty() { "Linux".into() } else { out.id.clone() };
        }
        out
    }
}

/// Open a URL with the desktop's default handler (used for release pages).
pub fn open_external(url: &str) {
    let opener = if in_flatpak() { "flatpak-spawn" } else { "xdg-open" };
    let mut cmd = std::process::Command::new(opener);
    if in_flatpak() {
        cmd.args(["--host", "xdg-open"]);
    }
    if let Err(err) = cmd
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        eprintln!("prism: could not open {url}: {err}");
    }
}
