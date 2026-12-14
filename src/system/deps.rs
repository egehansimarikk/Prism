//! Runtime dependency scanner and 1-click `pkexec` installer.
//!
//! The scan is pure filesystem inspection (shared-library and GStreamer plugin
//! directories, `PATH`, `/etc/os-release`, mount flags) so it is fast and needs
//! no `pkg-config` or development headers on end-user machines. Call [`scan`]
//! from `tokio::task::spawn_blocking`; it never touches the UI.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

use super::{OsRelease, in_flatpak, is_read_only_mount, which};
use crate::browser::hybrid_router;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Apt,
    Dnf,
    Pacman,
    Zypper,
    Unknown,
}

impl PackageManager {
    pub fn detect() -> Self {
        // Order matters: some distros ship secondary tools (e.g. `rpm` on Debian).
        if which("apt-get").is_some() {
            Self::Apt
        } else if which("dnf5").is_some() || which("dnf").is_some() {
            Self::Dnf
        } else if which("pacman").is_some() {
            Self::Pacman
        } else if which("zypper").is_some() {
            Self::Zypper
        } else {
            Self::Unknown
        }
    }
}

impl fmt::Display for PackageManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Apt => "apt",
            Self::Dnf => "dnf",
            Self::Pacman => "pacman",
            Self::Zypper => "zypper",
            Self::Unknown => "unknown package manager",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Immutability {
    /// OSTree deployment managed by `bootc` (image-based, Containerfile layering).
    Bootc,
    /// OSTree deployment managed by `rpm-ostree` (Silverblue, Kinoite, Bazzite…).
    RpmOstree,
    /// NixOS: packages come from the system configuration.
    Nix,
    /// `/usr` is mounted read-only (SteamOS, ABRoot, MicroOS transactional, …).
    ReadOnlyUsr,
}

#[derive(Debug, Clone)]
pub struct HostInfo {
    pub os: OsRelease,
    pub package_manager: PackageManager,
    pub immutability: Option<Immutability>,
    pub pkexec: Option<PathBuf>,
    pub sandboxed: bool,
}

impl HostInfo {
    pub fn detect() -> Self {
        let immutability = if Path::new("/run/ostree-booted").exists() {
            // Atomic desktops ship both tools; `rpm-ostree install` is the friendlier path there.
            // Pure bootc images (no rpm-ostree client) are layered via their Containerfile.
            Some(if which("rpm-ostree").is_none() && which("bootc").is_some() {
                Immutability::Bootc
            } else {
                Immutability::RpmOstree
            })
        } else if Path::new("/etc/NIXOS").exists() {
            Some(Immutability::Nix)
        } else if is_read_only_mount(Path::new("/usr")) {
            Some(Immutability::ReadOnlyUsr)
        } else {
            None
        };
        Self {
            os: OsRelease::load(),
            package_manager: PackageManager::detect(),
            immutability,
            pkexec: which("pkexec"),
            sandboxed: in_flatpak(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Component {
    WebKitGtk,
    GstBase,
    GstGood,
    GstBad,
    GstLibav,
    GstVaapi,
    CompatRuntime,
}

impl Component {
    pub const ALL: [Component; 7] = [
        Component::WebKitGtk,
        Component::GstBase,
        Component::GstGood,
        Component::GstBad,
        Component::GstLibav,
        Component::GstVaapi,
        Component::CompatRuntime,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::WebKitGtk => "WebKitGTK engine",
            Self::GstBase => "GStreamer base plugins",
            Self::GstGood => "GStreamer good plugins",
            Self::GstBad => "GStreamer bad plugins",
            Self::GstLibav => "GStreamer libav (H.264 / AAC)",
            Self::GstVaapi => "VA-API hardware video decoding",
            Self::CompatRuntime => "Chromium runtime (DRM / WebHID container)",
        }
    }

    pub fn required(self) -> bool {
        matches!(self, Self::WebKitGtk | Self::GstBase | Self::GstGood | Self::GstLibav)
    }

    /// Distro package names that provide this component.
    pub fn packages(self, host: &HostInfo) -> Vec<String> {
        use Component::*;
        use PackageManager::*;
        let names: &[&str] = match (host.package_manager, self) {
            (Apt, WebKitGtk) => &["libwebkit2gtk-4.1-0"],
            (Apt, GstBase) => &["gstreamer1.0-plugins-base"],
            (Apt, GstGood) => &["gstreamer1.0-plugins-good"],
            (Apt, GstBad) => &["gstreamer1.0-plugins-bad"],
            (Apt, GstLibav) => &["gstreamer1.0-libav"],
            (Apt, GstVaapi) => &["gstreamer1.0-vaapi"],
            (Apt, CompatRuntime) => return vec![apt_chromium_package(host)],

            (Dnf, WebKitGtk) => &["webkit2gtk4.1"],
            (Dnf, GstBase) => &["gstreamer1-plugins-base"],
            (Dnf, GstGood) => &["gstreamer1-plugins-good"],
            (Dnf, GstBad) => &["gstreamer1-plugins-bad-free"],
            (Dnf, GstLibav) => &["gstreamer1-plugin-libav"],
            (Dnf, GstVaapi) => &["gstreamer1-plugins-bad-free"],
            (Dnf, CompatRuntime) => &["chromium"],

            (Pacman, WebKitGtk) => &["webkit2gtk-4.1"],
            (Pacman, GstBase) => &["gst-plugins-base"],
            (Pacman, GstGood) => &["gst-plugins-good"],
            (Pacman, GstBad) => &["gst-plugins-bad"],
            (Pacman, GstLibav) => &["gst-libav"],
            (Pacman, GstVaapi) => &["gst-plugin-va"],
            (Pacman, CompatRuntime) => &["chromium"],

            (Zypper, WebKitGtk) => &["libwebkit2gtk-4_1-0"],
            (Zypper, GstBase) => &["gstreamer-plugins-base"],
            (Zypper, GstGood) => &["gstreamer-plugins-good"],
            (Zypper, GstBad) => &["gstreamer-plugins-bad"],
            (Zypper, GstLibav) => &["gstreamer-plugins-libav"],
            (Zypper, GstVaapi) => &["gstreamer-plugins-vaapi"],
            (Zypper, CompatRuntime) => &["chromium"],

            (Unknown, _) => &[],
        };
        names.iter().map(|s| s.to_string()).collect()
    }
}

/// Ubuntu ships Chromium as `chromium-browser` (snap shim); Debian and most
/// derivatives ship `chromium`. Ask apt which one actually has a candidate.
fn apt_chromium_package(host: &HostInfo) -> String {
    for candidate in ["chromium", "chromium-browser"] {
        let has_candidate = std::process::Command::new("apt-cache")
            .args(["policy", candidate])
            .output()
            .ok()
            .map(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                text.lines().any(|l| {
                    let l = l.trim();
                    l.starts_with("Candidate:") && !l.ends_with("(none)")
                })
            })
            .unwrap_or(false);
        if has_candidate {
            return candidate.to_string();
        }
    }
    if host.os.id == "ubuntu" { "chromium-browser".into() } else { "chromium".into() }
}

#[derive(Debug, Clone)]
pub struct ComponentStatus {
    pub component: Component,
    pub present: bool,
    pub detail: String,
    pub packages: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DepReport {
    pub host: HostInfo,
    pub components: Vec<ComponentStatus>,
}

/// Overall severity, used for the toolbar badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Ok,
    RecommendedMissing,
    RequiredMissing,
}

impl DepReport {
    pub fn missing(&self) -> impl Iterator<Item = &ComponentStatus> {
        self.components.iter().filter(|c| !c.present)
    }

    pub fn health(&self) -> Health {
        if self.missing().any(|c| c.component.required()) {
            Health::RequiredMissing
        } else if self.missing().next().is_some() {
            Health::RecommendedMissing
        } else {
            Health::Ok
        }
    }

    pub fn missing_packages(&self) -> Vec<String> {
        let set: BTreeSet<String> = self.missing().flat_map(|c| c.packages.iter().cloned()).collect();
        set.into_iter().collect()
    }

    /// Why 1-click installation is unavailable, if it is.
    pub fn install_blocker(&self) -> Option<String> {
        if self.host.sandboxed {
            return Some("Prism is running as a Flatpak; system packages are managed by the Flatpak runtime.".into());
        }
        if let Some(kind) = &self.host.immutability {
            return Some(immutable_hint(kind, &self.missing_packages()));
        }
        if self.host.package_manager == PackageManager::Unknown {
            return Some("No supported package manager (apt, dnf, pacman, zypper) was found.".into());
        }
        if self.host.pkexec.is_none() {
            return Some("pkexec (polkit) is not installed, so Prism cannot request administrator rights.".into());
        }
        if self.missing_packages().is_empty() {
            return Some("Everything is installed.".into());
        }
        None
    }

    pub fn install_plan(&self) -> Result<InstallPlan> {
        if let Some(reason) = self.install_blocker() {
            bail!(reason);
        }
        let packages = self.missing_packages();
        for p in &packages {
            // Names come from our own table, but never hand anything odd to a root shell.
            if !p.chars().all(|c| c.is_ascii_alphanumeric() || "-+._".contains(c)) {
                bail!("refusing suspicious package name {p:?}");
            }
        }
        let pkexec = self.host.pkexec.clone().ok_or_else(|| anyhow!("pkexec missing"))?;
        let list = packages.join(" ");
        let (args, display): (Vec<String>, String) = match self.host.package_manager {
            PackageManager::Apt => {
                // One polkit prompt for both refresh and install; Status-Fd gives machine-readable progress.
                let script = format!(
                    "export DEBIAN_FRONTEND=noninteractive; apt-get update -q && apt-get install -y -q -o APT::Status-Fd=1 {list}"
                );
                (
                    vec!["/bin/sh".into(), "-c".into(), script],
                    format!("pkexec apt-get install -y {list}"),
                )
            }
            PackageManager::Dnf => {
                let dnf = if which("dnf5").is_some() && which("dnf").is_none() { "dnf5" } else { "dnf" };
                let mut a = vec![dnf.to_string(), "install".into(), "-y".into()];
                a.extend(packages.iter().cloned());
                (a, format!("pkexec {dnf} install -y {list}"))
            }
            PackageManager::Pacman => {
                let mut a = vec!["pacman".into(), "-S".into(), "--needed".into(), "--noconfirm".into()];
                a.extend(packages.iter().cloned());
                (a, format!("pkexec pacman -S --needed --noconfirm {list}"))
            }
            PackageManager::Zypper => {
                let mut a = vec!["zypper".into(), "--non-interactive".into(), "install".into()];
                a.extend(packages.iter().cloned());
                (a, format!("pkexec zypper --non-interactive install {list}"))
            }
            PackageManager::Unknown => unreachable!("guarded by install_blocker"),
        };
        Ok(InstallPlan {
            program: pkexec,
            args,
            display,
            package_count: packages.len(),
        })
    }
}

fn immutable_hint(kind: &Immutability, packages: &[String]) -> String {
    let pkgs = if packages.is_empty() { "<packages>".to_string() } else { packages.join(" ") };
    let flatpak = "For DRM/WebHID sites, install Chromium from Flathub (`flatpak install flathub org.chromium.Chromium`); Prism detects it automatically.";
    match kind {
        Immutability::Bootc => format!(
            "This is an image-based (bootc) system, so Prism will not modify /usr. Add `RUN dnf install -y {pkgs}` to your image Containerfile, rebuild, then run `sudo bootc switch`/`bootc upgrade`. {flatpak}"
        ),
        Immutability::RpmOstree => format!(
            "This is an rpm-ostree system, so Prism will not modify /usr. Layer the packages with `rpm-ostree install {pkgs}` and reboot. {flatpak}"
        ),
        Immutability::Nix => format!(
            "This is NixOS: add the GStreamer plugins and Chromium to `environment.systemPackages` and rebuild. {flatpak}"
        ),
        Immutability::ReadOnlyUsr => format!(
            "/usr is mounted read-only, so packages must be installed through your OS image or layering tool. {flatpak}"
        ),
    }
}

#[derive(Debug, Clone)]
pub struct InstallPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Human-readable command shown in the wizard.
    pub display: String,
    pub package_count: usize,
}

#[derive(Debug, Clone)]
pub enum InstallEvent {
    Line(String),
    Progress(f32),
}

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

pub fn scan() -> DepReport {
    let host = HostInfo::detect();
    let lib_dirs = library_dirs();
    let plugin_dirs = gst_plugin_dirs(&lib_dirs);
    let has_plugin = |files: &[&str]| -> Option<PathBuf> {
        plugin_dirs
            .iter()
            .flat_map(|d| files.iter().map(move |f| d.join(f)))
            .find(|p| p.exists())
    };

    let components = Component::ALL
        .iter()
        .map(|&component| {
            let (present, detail) = match component {
                Component::WebKitGtk => {
                    let v41 = find_library(&lib_dirs, "libwebkit2gtk-4.1.so");
                    let v60 = find_library(&lib_dirs, "libwebkitgtk-6.0.so");
                    match (&v41, &v60) {
                        (Some(p), Some(_)) => (true, format!("{} (webkitgtk-6.0 also present)", p.display())),
                        (Some(p), None) => (true, p.display().to_string()),
                        // Prism links webkit2gtk-4.1; 6.0 alone is not enough.
                        (None, Some(_)) => (false, "Only webkitgtk-6.0 found; Prism needs webkit2gtk-4.1".into()),
                        (None, None) => (false, "webkit2gtk-4.1 not found".into()),
                    }
                }
                Component::GstBase => plugin_status(has_plugin(&["libgstplayback.so"]), "playback, typefind, audio/video convert"),
                Component::GstGood => plugin_status(has_plugin(&["libgstisomp4.so"]), "MP4 demuxing, RTP, PulseAudio"),
                Component::GstBad => plugin_status(has_plugin(&["libgstvideoparsersbad.so"]), "H.264/H.265 parsers, MSE helpers"),
                Component::GstLibav => plugin_status(has_plugin(&["libgstlibav.so"]), "FFmpeg decoders for H.264 / AAC"),
                Component::GstVaapi => plugin_status(has_plugin(&["libgstva.so", "libgstvaapi.so"]), "GPU video decode via VA-API"),
                Component::CompatRuntime => match hybrid_router::detect_runtime() {
                    Some(rt) => (true, rt.describe()),
                    None => (false, "Needed only for Widevine DRM and WebHID sites".into()),
                },
            };
            let packages = if present { Vec::new() } else { component.packages(&host) };
            ComponentStatus { component, present, detail, packages }
        })
        .collect();

    DepReport { host, components }
}

fn plugin_status(found: Option<PathBuf>, purpose: &str) -> (bool, String) {
    match found {
        Some(p) => (true, format!("{purpose} · {}", p.display())),
        None => (false, purpose.to_string()),
    }
}

fn multiarch_triple() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64-linux-gnu",
        "aarch64" => "aarch64-linux-gnu",
        "arm" => "arm-linux-gnueabihf",
        "riscv64" => "riscv64-linux-gnu",
        "powerpc64" => "powerpc64le-linux-gnu",
        _ => "x86_64-linux-gnu",
    }
}

fn library_dirs() -> Vec<PathBuf> {
    let triple = multiarch_triple();
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(extra) = std::env::var_os("LD_LIBRARY_PATH") {
        dirs.extend(std::env::split_paths(&extra));
    }
    for d in [
        format!("/usr/lib/{triple}"),
        format!("/lib/{triple}"),
        "/usr/lib64".into(),
        "/lib64".into(),
        "/usr/lib".into(),
        "/lib".into(),
        "/usr/local/lib".into(),
        "/run/current-system/sw/lib".into(),
    ] {
        dirs.push(PathBuf::from(d));
    }
    dirs.retain(|d| d.is_dir());
    dirs.dedup();
    dirs
}

fn find_library(dirs: &[PathBuf], prefix: &str) -> Option<PathBuf> {
    for dir in dirs {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(prefix) {
                    return Some(entry.path());
                }
            }
        }
    }
    // Last resort: the dynamic linker cache.
    let out = std::process::Command::new("ldconfig").arg("-p").output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|l| l.trim_start().starts_with(prefix))
        .and_then(|l| l.rsplit("=> ").next())
        .map(|p| PathBuf::from(p.trim()))
}

fn gst_plugin_dirs(lib_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for var in ["GST_PLUGIN_PATH_1_0", "GST_PLUGIN_PATH", "GST_PLUGIN_SYSTEM_PATH_1_0", "GST_PLUGIN_SYSTEM_PATH"] {
        if let Some(v) = std::env::var_os(var) {
            dirs.extend(std::env::split_paths(&v));
        }
    }
    dirs.extend(lib_dirs.iter().map(|d| d.join("gstreamer-1.0")));
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/share/gstreamer-1.0/plugins"));
    }
    dirs.retain(|d| d.is_dir());
    dirs.dedup();
    dirs
}

// ---------------------------------------------------------------------------
// Installation
// ---------------------------------------------------------------------------

/// Run the batched `pkexec` install, streaming every stdout/stderr line and a
/// best-effort progress fraction through `tx`. Resolves when the process exits.
pub async fn run_install(plan: InstallPlan, tx: UnboundedSender<InstallEvent>) -> Result<()> {
    let _ = tx.send(InstallEvent::Line(format!("$ {}", plan.display)));
    let mut child = Command::new(&plan.program)
        .args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to start {}", plan.program.display()))?;

    let stdout = child.stdout.take().context("no stdout pipe")?;
    let stderr = child.stderr.take().context("no stderr pipe")?;
    let expected = plan.package_count.max(1);

    let out_tx = tx.clone();
    let out_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut finished_units = 0usize;
        while let Ok(Some(line)) = lines.next_line().await {
            match parse_progress(&line, expected, &mut finished_units) {
                ProgressLine::Status(fraction, message) => {
                    let _ = out_tx.send(InstallEvent::Progress(fraction));
                    if let Some(m) = message {
                        let _ = out_tx.send(InstallEvent::Line(m));
                    }
                }
                ProgressLine::Text(fraction) => {
                    if let Some(f) = fraction {
                        let _ = out_tx.send(InstallEvent::Progress(f));
                    }
                    let _ = out_tx.send(InstallEvent::Line(line));
                }
            }
        }
    });
    let err_tx = tx.clone();
    let err_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = err_tx.send(InstallEvent::Line(line));
        }
    });

    let status = child.wait().await.context("installer did not run to completion")?;
    let _ = tokio::join!(out_task, err_task);

    match status.code() {
        Some(0) => {
            let _ = tx.send(InstallEvent::Progress(1.0));
            Ok(())
        }
        Some(126) => bail!("Authentication was cancelled."),
        Some(127) => bail!("Not authorized (polkit denied the request or pkexec could not run the command)."),
        Some(code) => bail!("Package manager exited with status {code}."),
        None => bail!("Package manager was terminated by a signal."),
    }
}

enum ProgressLine {
    /// apt `Status-Fd` line, already decoded (raw line suppressed).
    Status(f32, Option<String>),
    /// Ordinary output, optionally implying progress.
    Text(Option<f32>),
}

fn parse_progress(line: &str, expected: usize, finished_units: &mut usize) -> ProgressLine {
    // apt Status-Fd: "pmstatus:<pkg>:<percent>:<message>" / "dlstatus:<n>:<percent>:<message>"
    for (prefix, weight, offset) in [("dlstatus:", 0.3f32, 0.0f32), ("pmstatus:", 0.7, 0.3)] {
        if let Some(rest) = line.strip_prefix(prefix) {
            let mut parts = rest.splitn(3, ':');
            let _ = parts.next();
            let percent: f32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0.0);
            let message = parts.next().map(|m| format!("  {m}"));
            return ProgressLine::Status((offset + weight * percent / 100.0).clamp(0.0, 0.99), message);
        }
    }
    // dnf/pacman/zypper style counters: "(3/12)" or "[ 3/12]".
    let counter = line.find(['(', '[']).and_then(|start| {
        let tail = &line[start + 1..];
        let end = tail.find([')', ']'])?;
        let (a, b) = tail[..end].split_once('/')?;
        let (a, b): (f32, f32) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        (b > 0.0).then(|| (a / b).clamp(0.0, 0.99))
    });
    if counter.is_some() {
        return ProgressLine::Text(counter);
    }
    let lower = line.trim_start().to_ascii_lowercase();
    if lower.starts_with("setting up ") || lower.starts_with("installing") || lower.starts_with("installed:") {
        *finished_units += 1;
        return ProgressLine::Text(Some((*finished_units as f32 / (expected as f32 * 2.0)).min(0.95)));
    }
    ProgressLine::Text(None)
}

/// Plain-text report used by `prism --check-deps`.
pub fn render_report(report: &DepReport) -> String {
    let mut s = format!(
        "Host: {}\nPackage manager: {}\nImmutable: {}\npkexec: {}\n\n",
        report.host.os.pretty_name,
        report.host.package_manager,
        report
            .host
            .immutability
            .as_ref()
            .map(|i| format!("{i:?}"))
            .unwrap_or_else(|| "no".into()),
        report
            .host
            .pkexec
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "missing".into()),
    );
    for c in &report.components {
        s.push_str(&format!(
            "[{}] {:<44} {:<12} {}\n",
            if c.present { "ok" } else { "--" },
            c.component.name(),
            if c.component.required() { "required" } else { "recommended" },
            if c.present { c.detail.clone() } else { format!("missing → {}", c.packages.join(" ")) },
        ));
    }
    match report.install_plan() {
        Ok(plan) => s.push_str(&format!("\nInstall command: {}\n", plan.display)),
        Err(why) => s.push_str(&format!("\n{why}\n")),
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apt_status_fd_progress() {
        let mut n = 0;
        match parse_progress("pmstatus:gstreamer1.0-libav:50.0:Installing gstreamer1.0-libav", 1, &mut n) {
            ProgressLine::Status(f, Some(m)) => {
                assert!((f - 0.65).abs() < 1e-3);
                assert!(m.contains("Installing"));
            }
            _ => panic!("expected status line"),
        }
    }

    #[test]
    fn counter_progress() {
        let mut n = 0;
        match parse_progress("(3/4) installing gst-libav", 2, &mut n) {
            ProgressLine::Text(Some(f)) => assert!((f - 0.75).abs() < 1e-3),
            _ => panic!("expected counter progress"),
        }
    }
}
