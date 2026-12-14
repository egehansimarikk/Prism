//! Package-format-aware GitHub Releases self-updater.
//!
//! [`detect_install_kind`] works out how this binary was installed, and
//! [`perform_update`] applies the matching strategy: AppImage and portable
//! binaries are replaced atomically in place; `.deb`/`.rpm` installs are handed
//! to the system package manager through `pkexec`; Flatpak and immutable hosts
//! are never self-modified.

use std::fmt;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::{dir_is_writable, in_flatpak, is_read_only_mount, which};

pub const LATEST_RELEASE_API: &str = "https://api.github.com/repos/egehansimarikk/prism/releases/latest";
pub const RELEASES_PAGE: &str = "https://github.com/egehansimarikk/prism/releases/latest";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------------------------------------------------------------------------
// Installation-kind detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    AppImage { path: PathBuf },
    Flatpak,
    Deb { package: String, exe: PathBuf },
    Rpm { package: String, exe: PathBuf },
    Immutable { exe: PathBuf },
    Portable { exe: PathBuf },
    /// Lives in a system directory but no package manager owns it (e.g. `make install`).
    Unmanaged { exe: PathBuf },
}

impl InstallKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::AppImage { .. } => "AppImage",
            Self::Flatpak => "Flatpak",
            Self::Deb { .. } => ".deb",
            Self::Rpm { .. } => ".rpm",
            Self::Immutable { .. } => "Immutable / Read-Only",
            Self::Portable { .. } => "Binary",
            Self::Unmanaged { .. } => "Unmanaged",
        }
    }

    pub fn can_self_update(&self) -> bool {
        matches!(self, Self::AppImage { .. } | Self::Deb { .. } | Self::Rpm { .. } | Self::Portable { .. })
    }

    /// Explanation shown in the update modal.
    pub fn note(&self) -> String {
        match self {
            Self::AppImage { path } => format!("The AppImage at {} will be replaced in place.", path.display()),
            Self::Flatpak => "Prism is installed as a Flatpak. Update it with your software center or `flatpak update`.".into(),
            Self::Deb { package, .. } => format!("The new .deb will be installed over package `{package}` via pkexec apt-get."),
            Self::Rpm { package, .. } => format!("The new .rpm will be installed over package `{package}` via pkexec dnf."),
            Self::Immutable { .. } => "/usr is read-only on this system. Updates are delivered by the OS image or package layer; see the release page.".into(),
            Self::Portable { exe } => format!("The binary at {} will be replaced in place.", exe.display()),
            Self::Unmanaged { exe } => format!(
                "{} is in a system directory but not owned by a package; reinstall from the release page.",
                exe.display()
            ),
        }
    }
}

impl fmt::Display for InstallKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// The executable path, with the kernel's " (deleted)" suffix removed (it
/// appears after a package upgrade replaced the running binary).
pub fn current_exe_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let s = exe.to_string_lossy();
    Some(match s.strip_suffix(" (deleted)") {
        Some(clean) => PathBuf::from(clean),
        None => exe,
    })
}

pub fn detect_install_kind() -> InstallKind {
    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
        return InstallKind::AppImage { path: PathBuf::from(appimage) };
    }
    if in_flatpak() {
        return InstallKind::Flatpak;
    }
    let exe = current_exe_path().unwrap_or_else(|| PathBuf::from("/usr/bin/prism"));

    if exe.starts_with("/usr") || exe.starts_with("/opt") {
        if Path::new("/run/ostree-booted").exists() || is_read_only_mount(Path::new("/usr")) {
            return InstallKind::Immutable { exe };
        }
        if let Some(package) = dpkg_owner(&exe) {
            return InstallKind::Deb { package, exe };
        }
        if let Some(package) = rpm_owner(&exe) {
            return InstallKind::Rpm { package, exe };
        }
        return InstallKind::Unmanaged { exe };
    }
    InstallKind::Portable { exe }
}

fn dpkg_owner(exe: &Path) -> Option<String> {
    which("dpkg")?;
    let out = std::process::Command::new("dpkg").arg("-S").arg(exe).output().ok()?;
    if !out.status.success() {
        return None;
    }
    // "prism: /usr/bin/prism" (may be "prism:amd64: ...")
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?;
    let package = first.split(": ").next()?.split(':').next()?.trim();
    (!package.is_empty()).then(|| package.to_string())
}

fn rpm_owner(exe: &Path) -> Option<String> {
    which("rpm")?;
    let out = std::process::Command::new("rpm")
        .args(["-qf", "--queryformat", "%{NAME}"])
        .arg(exe)
        .output()
        .ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !name.is_empty() && !name.contains(' ')).then_some(name)
}

// ---------------------------------------------------------------------------
// GitHub release lookup
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: Version,
    pub tag: String,
    pub title: String,
    pub notes: String,
    pub html_url: String,
    pub assets: Vec<Asset>,
}

impl ReleaseInfo {
    pub fn is_newer_than_current(&self) -> bool {
        Version::parse(CURRENT_VERSION).map(|cur| self.version > cur).unwrap_or(false)
    }
}

pub fn http_client() -> Result<reqwest::Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert("X-GitHub-Api-Version", reqwest::header::HeaderValue::from_static("2022-11-28"));
    reqwest::Client::builder()
        .user_agent(concat!("Prism/", env!("CARGO_PKG_VERSION"), " (+https://github.com/egehansimarikk/prism)"))
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(15))
        .build()
        .context("failed to build HTTP client")
}

pub fn parse_version(tag: &str) -> Result<Version> {
    let trimmed = tag.trim().trim_start_matches(['v', 'V']);
    Version::parse(trimmed).with_context(|| format!("release tag {tag:?} is not a semantic version"))
}

pub async fn check_latest(client: &reqwest::Client) -> Result<ReleaseInfo> {
    let resp = client
        .get(LATEST_RELEASE_API)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("could not reach GitHub")?;
    match resp.status() {
        s if s.is_success() => {}
        reqwest::StatusCode::NOT_FOUND => bail!("No releases have been published yet."),
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS => {
            bail!("GitHub API rate limit reached; try again later.")
        }
        s => bail!("GitHub returned HTTP {s}"),
    }
    let release: GhRelease = resp.json().await.context("unexpected GitHub API response")?;
    if release.draft || release.prerelease {
        bail!("Latest release is a draft/pre-release; skipping.");
    }
    Ok(ReleaseInfo {
        version: parse_version(&release.tag_name)?,
        title: release.name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| release.tag_name.clone()),
        tag: release.tag_name,
        notes: summarize_notes(release.body.as_deref().unwrap_or_default()),
        html_url: release.html_url,
        assets: release.assets,
    })
}

/// Strip the heaviest markdown so notes read well in a plain Slint `Text`.
fn summarize_notes(body: &str) -> String {
    let mut out = Vec::new();
    for line in body.lines() {
        let t = line.trim_end();
        let t = t.trim_start_matches('#').trim_start();
        let t = if let Some(rest) = t.strip_prefix("* ").or_else(|| t.strip_prefix("- ")) {
            format!("•  {rest}")
        } else {
            t.to_string()
        };
        out.push(t.replace("**", "").replace('`', ""));
        if out.len() >= 60 {
            out.push("…".into());
            break;
        }
    }
    out.join("\n").trim().to_string()
}

fn arch_aliases() -> &'static [&'static str] {
    match std::env::consts::ARCH {
        "x86_64" => &["x86_64", "amd64", "x64"],
        "aarch64" => &["aarch64", "arm64"],
        "riscv64" => &["riscv64"],
        _ => &[std::env::consts::ARCH],
    }
}

/// Choose the release asset that matches the install kind and CPU architecture.
pub fn select_asset<'a>(kind: &InstallKind, release: &'a ReleaseInfo) -> Result<&'a Asset> {
    let arch = arch_aliases();
    let matches_arch = |name: &str| arch.iter().any(|a| name.contains(a));
    let pick = |pred: &dyn Fn(&str) -> bool| -> Option<&'a Asset> {
        let candidates: Vec<&Asset> = release.assets.iter().filter(|a| pred(&a.name.to_lowercase())).collect();
        candidates
            .iter()
            .copied()
            .find(|a| matches_arch(&a.name.to_lowercase()))
            .or_else(|| (candidates.len() == 1).then(|| candidates[0]))
    };
    let asset = match kind {
        InstallKind::AppImage { .. } => pick(&|n| n.ends_with(".appimage")),
        InstallKind::Deb { .. } => pick(&|n| n.ends_with(".deb")),
        InstallKind::Rpm { .. } => pick(&|n| n.ends_with(".rpm") && !n.ends_with(".src.rpm")),
        InstallKind::Portable { .. } => pick(&|n| n.ends_with(".tar.gz") || n.ends_with(".tgz")),
        other => bail!("{} installs cannot self-update", other.label()),
    };
    asset.ok_or_else(|| anyhow!("Release {} has no {} asset for {}", release.tag, kind.label(), std::env::consts::ARCH))
}

// ---------------------------------------------------------------------------
// Applying an update
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum UpdateProgress {
    Stage(String),
    /// Fraction 0..=1 of the current download.
    Download(f32),
    Log(String),
}

#[derive(Debug)]
pub enum UpdateOutcome {
    /// Update applied; exec this path to restart.
    Restart(PathBuf),
}

pub async fn perform_update<F>(kind: InstallKind, release: ReleaseInfo, progress: F) -> Result<UpdateOutcome>
where
    F: Fn(UpdateProgress) + Send + Sync,
{
    if !kind.can_self_update() {
        bail!(kind.note());
    }
    let asset = select_asset(&kind, &release)?.clone();
    let client = http_client()?;

    let work_dir = std::env::temp_dir().join(format!("prism-update-{}", release.version));
    if work_dir.exists() {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
    }
    tokio::fs::create_dir_all(&work_dir).await?;
    // apt's sandbox user (_apt) must be able to read the downloaded .deb.
    tokio::fs::set_permissions(&work_dir, std::fs::Permissions::from_mode(0o755)).await?;
    let file_name = Path::new(&asset.name)
        .file_name()
        .ok_or_else(|| anyhow!("bad asset name"))?
        .to_owned();
    let download_path = work_dir.join(&file_name);

    progress(UpdateProgress::Stage(format!("Downloading {}", asset.name)));
    download(&client, &asset, &download_path, &progress).await?;
    verify_checksum(&client, &release, &asset, &download_path, &progress).await?;
    tokio::fs::set_permissions(&download_path, std::fs::Permissions::from_mode(0o644)).await?;

    match &kind {
        InstallKind::AppImage { path } => {
            progress(UpdateProgress::Stage("Replacing AppImage".into()));
            atomic_replace(&download_path, path)?;
            Ok(UpdateOutcome::Restart(path.clone()))
        }
        InstallKind::Portable { exe } => {
            progress(UpdateProgress::Stage("Extracting archive".into()));
            let extracted = extract_binary(&download_path, &work_dir)?;
            progress(UpdateProgress::Stage("Replacing binary".into()));
            atomic_replace(&extracted, exe)?;
            Ok(UpdateOutcome::Restart(exe.clone()))
        }
        InstallKind::Deb { exe, .. } => {
            progress(UpdateProgress::Stage("Installing package (authentication required)".into()));
            let mut args: Vec<String> = vec![
                "env".into(),
                "DEBIAN_FRONTEND=noninteractive".into(),
                "apt-get".into(),
                "install".into(),
                "-y".into(),
            ];
            args.push(download_path.to_string_lossy().into_owned());
            run_privileged(&args, &progress).await?;
            Ok(UpdateOutcome::Restart(exe.clone()))
        }
        InstallKind::Rpm { exe, .. } => {
            if is_read_only_mount(Path::new("/usr")) {
                bail!("/usr is read-only; this system must be updated through its image/package layer.");
            }
            progress(UpdateProgress::Stage("Installing package (authentication required)".into()));
            let path = download_path.to_string_lossy().into_owned();
            let args: Vec<String> = if which("dnf5").is_some() || which("dnf").is_some() {
                let dnf = if which("dnf").is_some() { "dnf" } else { "dnf5" };
                vec![dnf.into(), "install".into(), "-y".into(), path]
            } else if which("zypper").is_some() {
                vec!["zypper".into(), "--non-interactive".into(), "install".into(), "--allow-unsigned-rpm".into(), path]
            } else {
                vec!["rpm".into(), "-Uvh".into(), path]
            };
            run_privileged(&args, &progress).await?;
            Ok(UpdateOutcome::Restart(exe.clone()))
        }
        other => bail!(other.note()),
    }
}

async fn download<F>(client: &reqwest::Client, asset: &Asset, dest: &Path, progress: &F) -> Result<()>
where
    F: Fn(UpdateProgress) + Send + Sync,
{
    let mut resp = client
        .get(&asset.browser_download_url)
        .header(reqwest::header::ACCEPT, "application/octet-stream")
        .send()
        .await
        .context("download request failed")?
        .error_for_status()
        .context("download failed")?;
    let total = resp.content_length().unwrap_or(asset.size).max(1);
    let mut file = tokio::fs::File::create(dest).await.with_context(|| format!("cannot create {}", dest.display()))?;
    let mut received: u64 = 0;
    let mut last_reported = -1i32;
    while let Some(chunk) = resp.chunk().await.context("download interrupted")? {
        file.write_all(&chunk).await?;
        received += chunk.len() as u64;
        let pct = ((received as f64 / total as f64) * 100.0) as i32;
        if pct != last_reported {
            last_reported = pct;
            progress(UpdateProgress::Download((received as f32 / total as f32).min(1.0)));
        }
    }
    file.flush().await?;
    file.sync_all().await?;
    progress(UpdateProgress::Log(format!("Downloaded {} ({} KiB)", asset.name, received / 1024)));
    Ok(())
}

/// Verify against `SHA256SUMS` / `<asset>.sha256` if the release publishes one.
async fn verify_checksum<F>(client: &reqwest::Client, release: &ReleaseInfo, asset: &Asset, file: &Path, progress: &F) -> Result<()>
where
    F: Fn(UpdateProgress) + Send + Sync,
{
    let wanted_side = format!("{}.sha256", asset.name).to_lowercase();
    let sums = release.assets.iter().find(|a| {
        let n = a.name.to_lowercase();
        n == wanted_side || n == "sha256sums" || n == "sha256sums.txt" || n == "checksums.txt"
    });
    let Some(sums) = sums else {
        progress(UpdateProgress::Log("No checksum file published with this release; skipping verification.".into()));
        return Ok(());
    };
    progress(UpdateProgress::Stage("Verifying checksum".into()));
    let text = client
        .get(&sums.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let expected = text
        .lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next().map(|n| n.trim_start_matches('*'));
            match name {
                Some(n) if n == asset.name => Some(hash.to_lowercase()),
                None if sums.name.to_lowercase() == wanted_side => Some(hash.to_lowercase()),
                _ => None,
            }
        })
        .next()
        .ok_or_else(|| anyhow!("{} does not list {}", sums.name, asset.name))?;

    let path = file.to_path_buf();
    let actual = tokio::task::spawn_blocking(move || -> Result<String> {
        let mut f = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut f, &mut hasher)?;
        Ok(format!("{:x}", hasher.finalize()))
    })
    .await??;

    if actual != expected {
        bail!("Checksum mismatch for {}: expected {expected}, got {actual}", asset.name);
    }
    progress(UpdateProgress::Log(format!("SHA-256 verified ({actual})")));
    Ok(())
}

/// Copy `src` next to `dest` (same filesystem), make it executable, fsync, then
/// `rename(2)` over `dest` so the swap is atomic even while `dest` is running.
fn atomic_replace(src: &Path, dest: &Path) -> Result<()> {
    let dir = dest.parent().ok_or_else(|| anyhow!("{} has no parent directory", dest.display()))?;
    if !dir_is_writable(dir) {
        bail!("{} is not writable by the current user", dir.display());
    }
    let staging = dir.join(format!(
        ".{}.prism-update",
        dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "prism".into())
    ));
    {
        let mut input = std::fs::File::open(src)?;
        let mut output = std::fs::File::create(&staging).with_context(|| format!("cannot write {}", staging.display()))?;
        std::io::copy(&mut input, &mut output)?;
        output.flush()?;
        output.sync_all()?;
    }
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))?;
    if let Err(e) = std::fs::rename(&staging, dest) {
        let _ = std::fs::remove_file(&staging);
        return Err(e).with_context(|| format!("could not replace {}", dest.display()));
    }
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Extract the `prism` executable from a release tarball into `work_dir`.
fn extract_binary(archive: &Path, work_dir: &Path) -> Result<PathBuf> {
    let out_dir = work_dir.join("extracted");
    std::fs::create_dir_all(&out_dir)?;
    let tar_gz = std::fs::File::open(archive)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(tar_gz));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let is_prism = path.file_name().is_some_and(|n| n == "prism");
        if is_prism && entry.header().entry_type().is_file() {
            let target = out_dir.join("prism");
            entry.unpack(&target)?;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
            return Ok(target);
        }
    }
    bail!("archive does not contain a `prism` executable")
}

async fn run_privileged<F>(args: &[String], progress: &F) -> Result<()>
where
    F: Fn(UpdateProgress) + Send + Sync,
{
    let pkexec = which("pkexec").ok_or_else(|| anyhow!("pkexec (polkit) is required to install system packages"))?;
    progress(UpdateProgress::Log(format!("$ pkexec {}", args.join(" "))));
    let output = Command::new(pkexec)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .context("failed to run pkexec")?;
    for line in String::from_utf8_lossy(&output.stdout).lines().chain(String::from_utf8_lossy(&output.stderr).lines()) {
        if !line.trim().is_empty() {
            progress(UpdateProgress::Log(line.to_string()));
        }
    }
    match output.status.code() {
        Some(0) => Ok(()),
        Some(126) => bail!("Authentication was cancelled."),
        Some(127) => bail!("Not authorized to install packages."),
        Some(c) => bail!("Package installation failed (exit status {c})."),
        None => bail!("Package installation was interrupted."),
    }
}

/// Replace the current process image with `path` (the freshly updated binary).
pub fn relaunch(path: &Path) -> Result<()> {
    std::process::Command::new(path)
        .args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .spawn()
        .with_context(|| format!("could not start {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(names: &[&str]) -> ReleaseInfo {
        ReleaseInfo {
            version: Version::new(9, 9, 9),
            tag: "v9.9.9".into(),
            title: String::new(),
            notes: String::new(),
            html_url: String::new(),
            assets: names
                .iter()
                .map(|n| Asset { name: n.to_string(), browser_download_url: String::new(), size: 0 })
                .collect(),
        }
    }

    #[test]
    fn version_tags() {
        assert_eq!(parse_version("v1.2.3").unwrap(), Version::new(1, 2, 3));
        assert!(parse_version("nightly").is_err());
    }

    #[test]
    fn picks_matching_assets() {
        let r = release(&[
            "prism_0.2.0_amd64.deb",
            "prism_0.2.0_arm64.deb",
            "prism-0.2.0-1.x86_64.rpm",
            "prism-0.2.0-1.src.rpm",
            "Prism-0.2.0-x86_64.AppImage",
            "prism-0.2.0-x86_64-linux.tar.gz",
        ]);
        if std::env::consts::ARCH != "x86_64" {
            return;
        }
        let exe = PathBuf::from("/usr/bin/prism");
        assert_eq!(select_asset(&InstallKind::Deb { package: "prism".into(), exe: exe.clone() }, &r).unwrap().name, "prism_0.2.0_amd64.deb");
        assert_eq!(select_asset(&InstallKind::Rpm { package: "prism".into(), exe }, &r).unwrap().name, "prism-0.2.0-1.x86_64.rpm");
        assert!(select_asset(&InstallKind::AppImage { path: "/x".into() }, &r).unwrap().name.ends_with(".AppImage"));
        assert!(select_asset(&InstallKind::Portable { exe: "/x".into() }, &r).unwrap().name.ends_with(".tar.gz"));
        assert!(select_asset(&InstallKind::Flatpak, &r).is_err());
    }
}
