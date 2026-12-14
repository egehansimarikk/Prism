//! Hybrid container router: hands DRM (Widevine) and WebHID sites to an
//! isolated Chromium-based "compat container".
//!
//! WebKitGTK ships no Widevine CDM and no WebHID, so those sites are opened in
//! a Chromium-family browser launched with `--app=<url>` (a chromeless app
//! window) and a dedicated profile under `~/.local/share/prism/compat-profile`.
//!
//! Two triggers exist:
//! 1. **Rules** — host suffixes from `[hybrid]` in `config.toml`, checked synchronously in
//!    the webview's navigation handler via [`RouteRules::matches`].
//! 2. **Detection** — [`DETECTOR_SCRIPT`] is injected at document start and
//!    reports `requestMediaKeySystemAccess("com.widevine.alpha")` and
//!    `navigator.hid.requestDevice()` calls back over wry IPC.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

use crate::config::Hybrid;

use crate::system::{is_executable, which};

pub const DEFAULT_DOMAINS: [&str; 5] = [
    "netflix.com",
    "open.spotify.com",
    "disneyplus.com",
    "usevia.app",
    "via.evove.top",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffReason {
    /// Matched a configured domain rule.
    Rule(String),
    /// Page requested a DRM key system (e.g. `com.widevine.alpha`).
    Drm(String),
    WebHid,
    /// User pressed the container toggle.
    Manual,
}

impl HandoffReason {
    pub fn describe(&self) -> String {
        match self {
            Self::Rule(domain) => format!("{domain} is configured to open in the compatibility container"),
            Self::Drm(key) => format!("Protected video ({key}) needs the compatibility container"),
            Self::WebHid => "WebHID device access needs the compatibility container".into(),
            Self::Manual => "Opened in the compatibility container".into(),
        }
    }
}

/// Shared rule matcher handed to webview callbacks. Clones share one list, so
/// edits from Settings apply to every open tab immediately.
#[derive(Debug, Clone, Default)]
pub struct RouteRules {
    domains: Rc<RefCell<Vec<String>>>,
}

/// Lower-case a user-entered rule and strip `*.`, schemes and paths.
pub fn clean_domain(d: &str) -> String {
    let d = d.trim().to_ascii_lowercase();
    let d = d.split("://").last().unwrap_or_default();
    let d = d.split('/').next().unwrap_or_default();
    d.trim_start_matches("*.").trim_start_matches('.').to_string()
}

impl RouteRules {
    pub fn new(domains: &[String]) -> Self {
        let rules = Self::default();
        rules.set(domains);
        rules
    }

    pub fn set(&self, domains: &[String]) {
        let mut cleaned: Vec<String> = domains.iter().map(|d| clean_domain(d)).filter(|d| !d.is_empty()).collect();
        cleaned.dedup();
        *self.domains.borrow_mut() = cleaned;
    }

    /// Return the rule that `url` matches, if any. Embeds (`/embed/...`) are
    /// ignored so a blog with a Spotify widget does not launch the container:
    /// on Linux the navigation handler also fires for sub-frames.
    pub fn matches(&self, url: &str) -> Option<String> {
        let parsed = url::Url::parse(url).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        if parsed.path().starts_with("/embed") {
            return None;
        }
        let host = parsed.host_str()?.to_ascii_lowercase();
        self.domains
            .borrow()
            .iter()
            .find(|rule| host == **rule || host.ends_with(&format!(".{rule}")))
            .cloned()
    }
}

// ---------------------------------------------------------------------------
// Runtime discovery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeKind {
    Native,
    /// Flatpak exported launcher, e.g. `/var/lib/flatpak/exports/bin/org.chromium.Chromium`.
    Flatpak { app_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatRuntime {
    pub binary: PathBuf,
    pub kind: RuntimeKind,
}

impl CompatRuntime {
    pub fn describe(&self) -> String {
        match &self.kind {
            RuntimeKind::Native => self.binary.display().to_string(),
            RuntimeKind::Flatpak { app_id } => format!("Flatpak {app_id}"),
        }
    }

    /// Flatpak browsers cannot see `~/.local/share/prism`, so their isolated
    /// profile lives in the app's own sandbox data dir instead.
    pub fn profile_dir(&self) -> Option<PathBuf> {
        let home = dirs::home_dir()?;
        Some(match &self.kind {
            RuntimeKind::Native => dirs::data_dir()?.join("prism").join("compat-profile"),
            RuntimeKind::Flatpak { app_id } => home.join(".var/app").join(app_id).join("data/prism-compat-profile"),
        })
    }

    /// Where Prism keeps the unpacked extensions it loads (inside the Flatpak
    /// sandbox's data dir for Flatpak runtimes, like the profile).
    pub fn extensions_dir(&self) -> Option<PathBuf> {
        let home = dirs::home_dir()?;
        Some(match &self.kind {
            RuntimeKind::Native => dirs::data_dir()?.join("prism").join("compat-extensions"),
            RuntimeKind::Flatpak { app_id } => home.join(".var/app").join(app_id).join("data/prism-compat-extensions"),
        })
    }

    /// Google-branded Chrome ignores `--load-extension` since version 137;
    /// Chromium, Brave, Vivaldi and Edge still honour it.
    pub fn supports_load_extension(&self) -> bool {
        let name = match &self.kind {
            RuntimeKind::Native => self.binary.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            RuntimeKind::Flatpak { app_id } => app_id.clone(),
        }
        .to_ascii_lowercase();
        !(name.contains("google-chrome") || name.contains("com.google.chrome"))
    }
}

/// Chromium-family binaries, best Widevine support first (Chrome bundles the
/// CDM; Brave and most distro Chromium builds fetch it via the component updater).
const NATIVE_CANDIDATES: [&str; 8] = [
    "google-chrome-stable",
    "google-chrome",
    "brave",
    "brave-browser",
    "chromium",
    "chromium-browser",
    "vivaldi-stable",
    "microsoft-edge-stable",
];

const FLATPAK_CANDIDATES: [&str; 3] = ["com.google.Chrome", "com.brave.Browser", "org.chromium.Chromium"];

/// Resolve the container runtime: an explicit binary (path or `PATH` name) wins,
/// otherwise auto-detect.
pub fn detect_runtime_with(custom: Option<&str>) -> Option<CompatRuntime> {
    if let Some(custom) = custom.map(str::trim).filter(|c| !c.is_empty()) {
        let expanded = match (custom.strip_prefix("~/"), dirs::home_dir()) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(custom),
        };
        let binary = if expanded.components().count() > 1 { Some(expanded) } else { which(custom) };
        if let Some(binary) = binary.filter(|b| is_executable(b)) {
            return Some(CompatRuntime { binary, kind: RuntimeKind::Native });
        }
    }
    detect_runtime()
}

pub fn detect_runtime() -> Option<CompatRuntime> {
    if let Some(binary) = NATIVE_CANDIDATES.iter().find_map(|name| which(name)) {
        return Some(CompatRuntime { binary, kind: RuntimeKind::Native });
    }
    let mut export_dirs = vec![PathBuf::from("/var/lib/flatpak/exports/bin")];
    if let Some(data) = dirs::data_dir() {
        export_dirs.insert(0, data.join("flatpak/exports/bin"));
    }
    for app_id in FLATPAK_CANDIDATES {
        for dir in &export_dirs {
            let launcher = dir.join(app_id);
            if is_executable(&launcher) {
                return Some(CompatRuntime {
                    binary: launcher,
                    kind: RuntimeKind::Flatpak { app_id: app_id.to_string() },
                });
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ContainerSession {
    /// `None` when the launch was delegated to an already-running instance
    /// (Chromium's singleton forwards the URL and the new process exits).
    child: Option<Child>,
    started: Instant,
}

/// Owns the runtime choice and the per-tab container processes. Lives on the UI thread.
pub struct HybridRouter {
    config: Hybrid,
    rules: RouteRules,
    runtime: Option<CompatRuntime>,
    sessions: HashMap<i32, ContainerSession>,
    /// Unpacked extensions passed with `--load-extension`.
    extension_dirs: Vec<PathBuf>,
    /// The extension set changed while a container ran (Chromium reads its
    /// flags only when the profile's first process starts).
    restart_needed: bool,
    next_utility: i32,
}

/// Container sessions not tied to a tab (Web Store, `chrome://extensions`)
/// use ids at and below this.
pub const UTILITY_BASE: i32 = -1000;

impl HybridRouter {
    pub fn new(config: &Hybrid) -> Self {
        let rules = RouteRules::new(&config.auto_redirect_domains);
        let runtime = detect_runtime_with(config.custom_container_binary.as_deref());
        Self {
            config: config.clone(),
            rules,
            runtime,
            sessions: HashMap::new(),
            extension_dirs: Vec::new(),
            restart_needed: false,
            next_utility: UTILITY_BASE,
        }
    }

    /// Apply edited `[hybrid]` settings: rules update live, the runtime is re-resolved.
    pub fn apply_config(&mut self, config: &Hybrid) {
        self.rules.set(&config.auto_redirect_domains);
        self.config = config.clone();
        self.refresh_runtime();
    }

    pub fn rules(&self) -> RouteRules {
        self.rules.clone()
    }

    /// Launch automatically (true) or only offer an "Open in container" banner (false).
    pub fn auto_handoff(&self) -> bool {
        !self.config.prompt_before_handoff
    }

    pub fn runtime(&self) -> Option<&CompatRuntime> {
        self.runtime.as_ref()
    }

    /// Re-run discovery, e.g. after the dependency wizard installed Chromium.
    pub fn refresh_runtime(&mut self) {
        self.runtime = detect_runtime_with(self.config.custom_container_binary.as_deref());
    }

    /// Close every container and delete the isolated profile (cookies, logins, Widevine state).
    pub fn reset_profile(&mut self) -> Result<PathBuf> {
        self.close_all();
        let runtime = self.runtime.clone().ok_or_else(|| anyhow!("No container runtime is configured."))?;
        let profile = runtime.profile_dir().ok_or_else(|| anyhow!("cannot resolve home directory"))?;
        if profile.exists() {
            std::fs::remove_dir_all(&profile).with_context(|| format!("cannot remove {}", profile.display()))?;
        }
        Ok(profile)
    }

    /// Set the unpacked extensions to load. Returns true when a running
    /// container must be restarted for the change to apply.
    pub fn set_extension_dirs(&mut self, dirs: Vec<PathBuf>) -> bool {
        if dirs == self.extension_dirs {
            return false;
        }
        self.extension_dirs = dirs;
        self.restart_needed = !self.sessions.is_empty();
        self.restart_needed
    }

    pub fn restart_needed(&self) -> bool {
        self.restart_needed && !self.sessions.is_empty()
    }

    /// The common command line: profile, first-run flags, extensions.
    fn command(&self, runtime: &CompatRuntime) -> Result<Command> {
        let profile = runtime.profile_dir().ok_or_else(|| anyhow!("cannot resolve home directory"))?;
        ensure_private_dir(&profile)?;
        let mut cmd = Command::new(&runtime.binary);
        cmd.arg(format!("--user-data-dir={}", profile.display())).args([
            "--no-first-run",
            "--no-default-browser-check",
            "--class=PrismCompat",
            "--ozone-platform-hint=auto",
        ]);
        let dirs: Vec<String> = self.extension_dirs.iter().filter(|d| d.is_dir()).map(|d| d.display().to_string()).collect();
        if !dirs.is_empty() && runtime.supports_load_extension() {
            cmd.arg(format!("--load-extension={}", dirs.join(",")));
        }
        cmd.args(&self.config.extra_args)
            // Prism forces GDK onto X11 for itself (see main.rs); the container should
            // pick the native session backend instead.
            .env_remove("GDK_BACKEND")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(cmd)
    }

    /// Open `url` (e.g. `chrome://extensions` or the Chrome Web Store) in a
    /// normal container window that is not tied to a tab.
    pub fn open_utility(&mut self, url: &str) -> Result<()> {
        let runtime = self
            .runtime
            .clone()
            .ok_or_else(|| anyhow!("No Chromium-based browser found. Install one from the dependency setup."))?;
        let mut cmd = self.command(&runtime)?;
        cmd.arg(url);
        let child = cmd.spawn().with_context(|| format!("failed to start {}", runtime.binary.display()))?;
        let id = self.next_utility;
        self.next_utility -= 1;
        self.sessions.insert(id, ContainerSession { child: Some(child), started: Instant::now() });
        Ok(())
    }

    pub fn is_active(&self, tab_id: i32) -> bool {
        self.sessions.contains_key(&tab_id)
    }

    /// Launch `url` in the compat container for `tab_id`. A second request for
    /// a tab that already has a container is ignored.
    pub fn launch(&mut self, tab_id: i32, url: &str) -> Result<()> {
        if self.sessions.contains_key(&tab_id) {
            return Ok(());
        }
        let parsed = url::Url::parse(url).with_context(|| format!("invalid URL {url:?}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(anyhow!("only http(s) pages can open in the container"));
        }
        let runtime = self
            .runtime
            .clone()
            .ok_or_else(|| anyhow!("No Chromium-based browser found. Install one from the dependency setup."))?;
        let mut cmd = self.command(&runtime)?;
        cmd.arg(format!("--app={}", parsed.as_str()));
        let child = cmd
            .spawn()
            .with_context(|| format!("failed to start {}", runtime.binary.display()))?;

        self.sessions.insert(
            tab_id,
            ContainerSession { child: Some(child), started: Instant::now() },
        );
        Ok(())
    }

    /// Close the container belonging to `tab_id` (kills our process if we own it).
    pub fn close(&mut self, tab_id: i32) {
        if let Some(mut session) = self.sessions.remove(&tab_id) {
            if let Some(child) = session.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    pub fn close_all(&mut self) {
        let ids: Vec<i32> = self.sessions.keys().copied().collect();
        for id in ids {
            self.close(id);
        }
        self.restart_needed = false;
    }

    /// Reap exited processes. Returns tab ids whose container session ended.
    pub fn poll(&mut self) -> Vec<i32> {
        let mut ended = Vec::new();
        for (&tab_id, session) in self.sessions.iter_mut() {
            let Some(child) = session.child.as_mut() else { continue };
            match child.try_wait() {
                Ok(None) => {}
                // A quick clean exit means Chromium forwarded the URL to an
                // instance already running with this profile: keep the session.
                Ok(Some(status)) if status.success() && session.started.elapsed() < DELEGATION_WINDOW => {
                    session.child = None;
                }
                _ => ended.push(tab_id),
            }
        }
        for id in &ended {
            self.sessions.remove(id);
        }
        // Delegated sessions live inside an owner process; when the last owner
        // we launched exits, every window of that instance is gone.
        let owner_exited = !ended.is_empty();
        let owner_alive = self.sessions.values().any(|s| s.child.is_some());
        if owner_exited && !owner_alive {
            let orphans: Vec<i32> = self.sessions.keys().copied().collect();
            for id in orphans {
                self.sessions.remove(&id);
                ended.push(id);
            }
        }
        ended
    }
}

const DELEGATION_WINDOW: Duration = Duration::from_secs(4);

impl Drop for HybridRouter {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Injected at document start in every frame. Reports DRM and WebHID usage to
/// Rust over `window.ipc` and rejects the request so pages fail fast instead of
/// hanging while the container opens.
pub const DETECTOR_SCRIPT: &str = r#"
(function () {
  if (window.__prismDetector) return;
  window.__prismDetector = true;
  var topUrl = (function () { try { return window.top.location.href; } catch (e) { return location.href; } })();
  function report(kind, detail) {
    try {
      window.ipc.postMessage(JSON.stringify({ type: "prism-handoff", kind: kind, detail: String(detail || ""), url: topUrl }));
    } catch (e) {}
  }
  var nav = window.navigator;
  var drm = /widevine|playready|fairplay/i;
  var original = typeof nav.requestMediaKeySystemAccess === "function" ? nav.requestMediaKeySystemAccess.bind(nav) : null;
  nav.requestMediaKeySystemAccess = function (keySystem, configs) {
    if (drm.test(String(keySystem))) {
      report("drm", keySystem);
      return Promise.reject(new DOMException("Prism: " + keySystem + " runs in the compatibility container", "NotSupportedError"));
    }
    return original ? original(keySystem, configs) : Promise.reject(new DOMException("EME unavailable", "NotSupportedError"));
  };
  if (!("hid" in nav)) {
    var hid = {
      onconnect: null,
      ondisconnect: null,
      getDevices: function () { return Promise.resolve([]); },
      requestDevice: function () {
        report("webhid", "");
        return Promise.reject(new DOMException("Prism: WebHID runs in the compatibility container", "NotSupportedError"));
      },
      addEventListener: function () {},
      removeEventListener: function () {},
      dispatchEvent: function () { return false; }
    };
    try { Object.defineProperty(Navigator.prototype, "hid", { get: function () { return hid; }, configurable: true }); } catch (e) {}
  }
})();
"#;

/// Message posted by [`DETECTOR_SCRIPT`].
#[derive(Debug, Deserialize)]
pub struct DetectorMessage {
    #[serde(rename = "type")]
    pub kind_tag: String,
    pub kind: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub url: String,
}

impl DetectorMessage {
    pub fn parse(body: &str) -> Option<(HandoffReason, String)> {
        let msg: DetectorMessage = serde_json::from_str(body).ok()?;
        if msg.kind_tag != "prism-handoff" {
            return None;
        }
        let reason = match msg.kind.as_str() {
            "drm" => HandoffReason::Drm(msg.detail),
            "webhid" => HandoffReason::WebHid,
            _ => return None,
        };
        Some((reason, msg.url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_extension_capability() {
        let native = |b: &str| CompatRuntime { binary: PathBuf::from(b), kind: RuntimeKind::Native };
        assert!(!native("/usr/bin/google-chrome-stable").supports_load_extension());
        assert!(native("/usr/bin/chromium").supports_load_extension());
        assert!(native("/usr/bin/brave-browser").supports_load_extension());
        let flatpak = |id: &str| CompatRuntime { binary: PathBuf::from("/x"), kind: RuntimeKind::Flatpak { app_id: id.into() } };
        assert!(!flatpak("com.google.Chrome").supports_load_extension());
        assert!(flatpak("org.chromium.Chromium").supports_load_extension());
        assert!(flatpak("org.chromium.Chromium").extensions_dir().unwrap().ends_with(".var/app/org.chromium.Chromium/data/prism-compat-extensions"));
    }

    #[test]
    fn rule_matching() {
        let rules = RouteRules::new(&DEFAULT_DOMAINS.map(String::from));
        assert_eq!(rules.matches("https://www.netflix.com/browse").as_deref(), Some("netflix.com"));
        assert_eq!(rules.matches("https://open.spotify.com/album/1").as_deref(), Some("open.spotify.com"));
        assert_eq!(rules.matches("https://open.spotify.com/embed/track/1"), None);
        assert_eq!(rules.matches("https://spotify.com/"), None);
        assert_eq!(rules.matches("https://notnetflix.com/"), None);
        assert_eq!(rules.matches("about:blank"), None);
        rules.clone().set(&["https://*.Example.org/path".to_string()]);
        assert_eq!(rules.matches("https://a.example.org/").as_deref(), Some("example.org"), "clones share live rules");
        assert_eq!(rules.matches("https://www.netflix.com/"), None);
    }

    #[test]
    fn detector_messages() {
        let (reason, url) = DetectorMessage::parse(
            r#"{"type":"prism-handoff","kind":"drm","detail":"com.widevine.alpha","url":"https://x.test/"}"#,
        )
        .unwrap();
        assert_eq!(reason, HandoffReason::Drm("com.widevine.alpha".into()));
        assert_eq!(url, "https://x.test/");
        assert!(DetectorMessage::parse(r#"{"type":"other","kind":"drm"}"#).is_none());
    }
}
