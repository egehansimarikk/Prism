//! An optional Chromium runtime with H.264 and AAC, fetched when the user asks for it.
//!
//! The released packages bundle the stock CEF, which cannot play H.264 or AAC.
//! A build that can is too large and too slow to make for most people, so the
//! settings page offers a prebuilt one: a small manifest on a fixed https host
//! names a `.tar.zst`; Prism downloads it, checks size and SHA-256, unpacks it
//! next to a copy of its own binary under `<data>/cef-runtime/` and, from the
//! next start on, runs that copy instead.
//!
//! Why a copy of the binary: `libcef.so` is linked in (`DT_NEEDED`, found
//! through `$ORIGIN`), so the runtime cannot be swapped inside a running
//! process. Starting the copy that sits beside the downloaded files gives
//! exactly the layout of an installed package: Chromium's child processes,
//! which start `/proc/self/exe` again, and its resource lookup need no
//! `LD_LIBRARY_PATH` or settings, and nothing leaks into the programs Prism
//! starts. [`real_exe`] still names the real binary for launchers.
//!
//! Nothing here runs unless the user enabled it, and it can never leave Prism
//! unable to start: a runtime has to pass `prism --version` before it is used,
//! a start with it that does not reach a working Chromium is undone, and
//! `PRISM_STOCK_CEF=1` skips it altogether.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::profiles;

/// Where the manifest lives. Fixed: the runtime is native code, so the host that may
/// supply it is not a setting.
pub const MANIFEST_URL: &str = "https://koon-os.duckdns.org/prism/cef/manifest.json";
/// The CEF release this binary was built against (`major.minor.patch`); a runtime must be the same one.
pub const COMPILED: &str = env!("PRISM_CEF_VERSION");

/// Set in a process that runs from a downloaded runtime: that runtime's folder.
const ACTIVE: &str = "PRISM_CEF_RUNTIME";
/// Set beside [`ACTIVE`]: the binary the copy was made from.
const REAL_EXE: &str = "PRISM_REAL_EXE";
/// Set to anything to run from the bundled runtime whatever was chosen.
const STOCK: &str = "PRISM_STOCK_CEF";

const SUPPORTED: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));
const MAX_DOWNLOAD: u64 = 1 << 30;
const MAX_UNPACKED: u64 = 3 << 30;
const MAX_FILES: usize = 2000;
const MAX_MANIFEST: usize = 64 << 10;
const REQUIRED: [&str; 4] = ["libcef.so", "icudtl.dat", "resources.pak", "v8_context_snapshot.bin"];
const COPY: &str = "prism";
/// `prism.new.<pid>` is a copy that is being made.
const TEMP: &str = ".new.";
const COMPLETE: &str = ".complete";
/// What CEF's own `vk_swiftshader_icd.json` says; the prebuilt package may leave it out.
const SWIFTSHADER_ICD: &str = r#"{"file_format_version": "1.0.0", "ICD": {"library_path": "./libvk_swiftshader.so", "api_version": "1.0.5"}}"#;

pub fn root() -> PathBuf {
    profiles::data_root().join("cef-runtime")
}

// ---------------------------------------------------------------- the manifest

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Manifest {
    pub cef_version: String,
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

impl Manifest {
    /// The CEF release without the commit and Chromium suffix: `158.0.6`.
    pub fn release(&self) -> &str {
        self.cef_version.split('+').next().unwrap_or_default()
    }

    /// Whether this Prism may download and run it. `from` is where the manifest came from.
    pub fn check(&self, from: &str) -> Result<()> {
        if self.release() != COMPILED {
            bail!("The runtime is CEF {}, but this Prism needs CEF {COMPILED}.", self.release());
        }
        let safe = |c: char| c.is_ascii_alphanumeric() || "._+-".contains(c);
        if self.cef_version.len() > 100 || !self.cef_version.chars().all(safe) {
            bail!("The runtime's version is not valid.");
        }
        let url = url::Url::parse(&self.url).context("The runtime's address is not valid.")?;
        let origin = url::Url::parse(from).context("The manifest's address is not valid.")?;
        if url.scheme() != "https" || url.host_str().is_none() || url.host_str() != origin.host_str() {
            bail!("The runtime has to come from {} over https.", origin.host_str().unwrap_or_default());
        }
        if self.sha256.len() != 64 || !self.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("The runtime's checksum is not valid.");
        }
        if self.size_bytes == 0 || self.size_bytes > MAX_DOWNLOAD {
            bail!("The runtime's size is not valid.");
        }
        Ok(())
    }

    fn dir_name(&self) -> String {
        format!("{}-{}", self.release(), &self.sha256.to_ascii_lowercase()[..8])
    }
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("Prism/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .context("failed to build HTTP client")
}

/// Ask for `url`. A failure names the address and, if the server answered, its HTTP status.
async fn get(url: &str) -> Result<reqwest::Response> {
    let response = match tokio::time::timeout(Duration::from_secs(30), client()?.get(url).send()).await {
        Err(_) => bail!("{url} did not answer within 30 seconds."),
        Ok(response) => response.map_err(reqwest::Error::without_url).with_context(|| format!("Could not reach {url}."))?,
    };
    let status = response.status();
    if !status.is_success() {
        bail!("{url} answered with HTTP status {status}.");
    }
    // A web server that falls back to its home page answers 200 for a file it does not have.
    let kind = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    if kind.is_some_and(|kind| kind.starts_with("text/html")) {
        bail!("{url} answered with a web page (HTTP status {status}) instead of the file, so the file is missing on the server.");
    }
    Ok(response)
}

/// What the server offers, checked against this Prism.
pub async fn fetch_manifest(url: &str) -> Result<Manifest> {
    let mut response = get(url).await?;
    let mut body = Vec::new();
    loop {
        let chunk = match tokio::time::timeout(Duration::from_secs(20), response.chunk()).await {
            Err(_) => bail!("{url} stopped sending data."),
            Ok(chunk) => chunk.map_err(reqwest::Error::without_url).with_context(|| format!("{url} stopped answering."))?,
        };
        let Some(chunk) = chunk else { break };
        body.extend_from_slice(&chunk);
        if body.len() > MAX_MANIFEST {
            bail!("The runtime's manifest is too large.");
        }
    }
    let manifest: Manifest = serde_json::from_slice(&body).with_context(|| format!("The runtime's manifest at {url} is not valid."))?;
    manifest.check(url)?;
    Ok(manifest)
}

// ----------------------------------------------------------------- the state

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Installed {
    /// The full CEF version, `158.0.6+g23f1736+chromium-158.0.8127.89`.
    pub version: String,
    /// Folder under [`root`].
    pub dir: String,
    pub sha256: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// Start with the installed runtime.
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    installed: Option<Installed>,
    /// Identity of the binary the copy was made from.
    #[serde(default)]
    copied_stamp: Option<Stamp>,
    /// The copy answered `--version` with this runtime.
    #[serde(default)]
    verified: bool,
    /// Identity of the `libcef.so` that was verified: another one is checked again.
    #[serde(default)]
    verified_lib_stamp: Option<Stamp>,
    /// A process that began to start with the runtime and has not said yet that it works.
    #[serde(default)]
    starting: Option<u32>,
    /// Why the runtime was switched off by itself.
    #[serde(default)]
    failure: Option<String>,
}

impl State {
    fn load(root: &Path) -> Self {
        let path = root.join("state.json");
        let read = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(anyhow::Error::from),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(err) => Err(err.into()),
        };
        read.unwrap_or_else(|err| {
            eprintln!("prism: cannot read {}: {err:#}", path.display());
            Self::default()
        })
    }

    fn save(&self, root: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        profiles::write_atomic(&root.join("state.json"), &bytes).context("could not remember the runtime's state")
    }

    /// [`State::save`] where nobody can be told but the log.
    fn save_or_log(&self, root: &Path) {
        if let Err(err) = self.save(root) {
            eprintln!("prism: {err:#}");
        }
    }

    /// Switch the runtime off and say why.
    fn disable(&mut self, why: impl std::fmt::Display) {
        self.enabled = false;
        self.starting = None;
        self.failure = Some(why.to_string());
    }

    fn dir(&self, root: &Path) -> Option<PathBuf> {
        self.installed.as_ref().map(|i| root.join(&i.dir))
    }
}

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// What identifies a file as "the same one as before". Size and modification time alone miss an
/// upgrade whose binary has the same size (a version bump) and whose package keeps the build's
/// mtime; the change time cannot be set by a package manager, and a replaced file is a new inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    ino: u64,
}

fn stamp(exe: &Path) -> Result<Stamp> {
    let meta = fs::metadata(exe).with_context(|| format!("cannot read {}", exe.display()))?;
    Ok(Stamp { size: meta.len(), mtime: (meta.mtime(), meta.mtime_nsec()), ctime: (meta.ctime(), meta.ctime_nsec()), ino: meta.ino() })
}

/// A runtime folder is usable when it was fully unpacked and has what Chromium loads.
fn complete(dir: &Path) -> bool {
    dir.join(COMPLETE).is_file() && check_layout(dir).is_ok()
}

fn check_layout(dir: &Path) -> Result<()> {
    for name in REQUIRED {
        match fs::metadata(dir.join(name)) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {}
            _ => bail!("The runtime is missing {name}."),
        }
    }
    if !dir.join("locales").is_dir() {
        bail!("The runtime is missing its locales.");
    }
    Ok(())
}

// -------------------------------------------------------------- the start-up

/// The folder of the runtime this process runs from, if it is not the bundled one.
pub fn active() -> Option<PathBuf> {
    std::env::var_os(ACTIVE).map(PathBuf::from)
}

/// The binary the user installed, also while this process is its copy.
pub fn real_exe() -> Option<PathBuf> {
    std::env::var_os(REAL_EXE).map(PathBuf::from)
}

/// Start again from the downloaded runtime, if the user chose it. Returns when there is
/// nothing to do or it cannot be used; on success the process is replaced and this never returns.
/// Call before anything else that matters, in the browser process only.
pub fn use_installed() {
    if !SUPPORTED || active().is_some() || std::env::var_os(STOCK).is_some() {
        return;
    }
    let root = root();
    let mut state = State::load(&root);
    forget_unused(&root, &state);
    if !state.enabled {
        return;
    }
    let Ok(real) = std::env::current_exe() else { return };
    match prepare(&root, &mut state, &real) {
        Ok(copy) => {
            state.starting = Some(std::process::id());
            // Without this note a start that crashes would be tried again for ever.
            match state.save(&root) {
                Ok(()) => {
                    let dir = copy.parent().map(Path::to_path_buf).unwrap_or_default();
                    let error = Command::new(&copy).args(std::env::args_os().skip(1)).env(ACTIVE, dir).env(REAL_EXE, &real).exec();
                    state.disable(format!("Prism could not start {}: {error}", copy.display()));
                }
                Err(err) => state.disable(format!("{err:#}")),
            }
        }
        Err(err) => state.disable(format!("{err:#}")),
    }
    state.save_or_log(&root);
    eprintln!("prism: the downloaded Chromium runtime is off: {}", state.failure.as_deref().unwrap_or_default());
}

/// Everything that has to be true before the copy is started; returns its path.
fn prepare(root: &Path, state: &mut State, real: &Path) -> Result<PathBuf> {
    if let Some(pid) = state.starting.take()
        && pid != std::process::id()
        && !alive(pid)
    {
        bail!("Prism stopped while it started with the runtime last time.");
    }
    let Some(dir) = state.dir(root).filter(|d| complete(d)) else { bail!("The downloaded runtime under {} is gone or incomplete.", root.display()) };
    // A Prism that moved on to another CEF release cannot use the one that was downloaded for the old one.
    let release = state.installed.as_ref().and_then(|i| i.version.split('+').next()).unwrap_or_default();
    if release != COMPILED {
        bail!("The downloaded runtime is CEF {release}, but this Prism needs CEF {COMPILED}. Download it again.");
    }
    ensure_copy(&dir, real, state)?;
    let lib = stamp(&dir.join("libcef.so"))?;
    if !state.verified || state.verified_lib_stamp != Some(lib) {
        verify(&dir.join(COPY), &dir)?;
        (state.verified, state.verified_lib_stamp) = (true, Some(lib));
    }
    Ok(dir.join(COPY))
}

/// The copy of Prism beside the runtime, made again after Prism itself changed or when the copy is damaged.
fn ensure_copy(dir: &Path, real: &Path, state: &mut State) -> Result<()> {
    // Taken before copying: a Prism replaced meanwhile only makes the next start copy again.
    let wanted = stamp(real)?;
    let copy = dir.join(COPY);
    let intact = fs::metadata(&copy).is_ok_and(|m| m.is_file() && m.len() == wanted.size);
    if state.copied_stamp == Some(wanted) && intact {
        return Ok(());
    }
    forget_temporary_copies(dir);
    // One name per process: profiles share this folder and may start together after an upgrade.
    let tmp = dir.join(format!("{COPY}{TEMP}{}", std::process::id()));
    let placed = (|| {
        fs::copy(real, &tmp).with_context(|| format!("cannot copy {}", real.display()))?;
        // Written out before the rename, so a crash cannot leave an empty file under the real name.
        File::open(&tmp).and_then(|file| file.sync_all()).with_context(|| format!("cannot write {}", tmp.display()))?;
        fs::rename(&tmp, &copy).with_context(|| format!("cannot replace {}", copy.display()))
    })();
    if let Err(err) = placed {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    state.copied_stamp = Some(wanted);
    state.verified = false;
    Ok(())
}

/// Delete what a process that died while copying left behind.
fn forget_temporary_copies(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(owner) = name.strip_prefix(&format!("{COPY}{TEMP}")) else { continue };
        if owner.parse::<u32>().is_ok_and(|pid| pid != std::process::id() && alive(pid)) {
            continue;
        }
        let _ = fs::remove_file(entry.path());
    }
}

/// Run `prism --version` from the copy: it links `libcef.so`, so this fails when the runtime does not fit.
fn verify(copy: &Path, dir: &Path) -> Result<()> {
    let mut child = Command::new(copy)
        .arg("--version")
        .env(ACTIVE, dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("The runtime cannot be started: cannot run {}.", copy.display()))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait().context("The runtime cannot be checked.")? {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("The runtime did not start within 30 seconds.");
            }
            None => std::thread::sleep(Duration::from_millis(40)),
        }
    };
    let (mut out, mut err) = (String::new(), String::new());
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut out);
    }
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut err);
    }
    if !status.success() || !out.starts_with("prism") {
        let reason = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("it exited without a message");
        bail!("The runtime does not work on this system: {reason}");
    }
    Ok(())
}

/// Delete runtimes that are no longer the installed one.
fn forget_unused(root: &Path, state: &State) {
    let keep = state.installed.as_ref().map(|i| i.dir.as_str());
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let stale = entry.path().is_dir() && Some(name.as_str()) != keep;
        if stale && (name.ends_with(".partial") || name == "download" || name.contains('-')) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Chromium is up in this process: the runtime works.
pub fn started() {
    if active().is_none() {
        return;
    }
    let root = root();
    let mut state = State::load(&root);
    if state.starting == Some(std::process::id()) {
        state.starting = None;
        state.save_or_log(&root);
    }
}

/// Chromium did not start. From the downloaded runtime, undo the choice and start again without it;
/// otherwise just return.
pub fn start_failed(error: &anyhow::Error) {
    if active().is_none() {
        return;
    }
    let root = root();
    let mut state = State::load(&root);
    state.disable(format!("Chromium did not start with it: {error:#}"));
    state.save_or_log(&root);
    let Some(real) = real_exe() else { return };
    eprintln!("prism: going back to the bundled Chromium: {error:#}");
    let _ = Command::new(real).args(std::env::args_os().skip(1)).env_remove(ACTIVE).env_remove(REAL_EXE).env(STOCK, "1").exec();
}

// ------------------------------------------------------------------ restart

static RESTART: AtomicBool = AtomicBool::new(false);

/// Ask for Prism to start again once it has closed (see `main`).
pub fn request_restart() {
    RESTART.store(true, Ordering::Release);
}

pub fn restart_requested() -> bool {
    RESTART.load(Ordering::Acquire)
}

/// Replace this process with a fresh Prism, which decides again which runtime to use.
/// Only returns when that failed.
pub fn relaunch(args: &[OsString]) -> io::Error {
    let exe = real_exe().or_else(|| std::env::current_exe().ok()).unwrap_or_else(|| PathBuf::from("prism"));
    Command::new(exe).args(args).env_remove(ACTIVE).env_remove(REAL_EXE).env_remove(STOCK).exec()
}

// -------------------------------------------------------------------- status

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Phase {
    Idle,
    Manifest,
    Download,
    Unpack,
    Check,
    Done,
    Failed,
    Cancelled,
}

impl Phase {
    fn name(self) -> &'static str {
        ["idle", "manifest", "download", "unpack", "check", "done", "failed", "cancelled"][self as usize]
    }

    fn of(value: u8) -> Self {
        [Self::Idle, Self::Manifest, Self::Download, Self::Unpack, Self::Check, Self::Done, Self::Failed, Self::Cancelled]
            .get(value as usize)
            .copied()
            .unwrap_or(Self::Idle)
    }
}

/// The one installation that can run at a time, as the settings page sees it.
struct Job {
    running: AtomicBool,
    cancel: AtomicBool,
    phase: AtomicU8,
    done: AtomicU64,
    total: AtomicU64,
    error: Mutex<Option<String>>,
}

static JOB: Job = Job::new();

impl Job {
    const fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            phase: AtomicU8::new(0),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            error: Mutex::new(None),
        }
    }

    fn set(&self, phase: Phase) {
        self.phase.store(phase as u8, Ordering::Release);
    }

    fn reset(&self) {
        self.cancel.store(false, Ordering::Release);
        self.done.store(0, Ordering::Release);
        self.total.store(0, Ordering::Release);
        *self.error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.set(Phase::Manifest);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub supported: bool,
    /// The release this Prism needs.
    pub needs: &'static str,
    pub host: String,
    pub installed: Option<Installed>,
    pub enabled: bool,
    /// This process runs from the downloaded runtime.
    pub active: bool,
    pub failure: Option<String>,
    pub job: JobStatus,
}

#[derive(Debug, Serialize)]
pub struct JobStatus {
    pub phase: &'static str,
    pub running: bool,
    pub done: u64,
    pub total: u64,
    pub error: Option<String>,
}

pub fn status() -> Status {
    let state = State::load(&root());
    let host = url::Url::parse(MANIFEST_URL).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
    Status {
        supported: SUPPORTED,
        needs: COMPILED,
        host,
        installed: state.installed.filter(|i| complete(&root().join(&i.dir))),
        enabled: state.enabled,
        active: active().is_some(),
        failure: state.failure,
        job: JobStatus {
            phase: Phase::of(JOB.phase.load(Ordering::Acquire)).name(),
            running: JOB.running.load(Ordering::Acquire),
            done: JOB.done.load(Ordering::Acquire),
            total: JOB.total.load(Ordering::Acquire),
            error: JOB.error.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        },
    }
}

// ------------------------------------------------------------- installation

/// Download, check and install the runtime in the background; follow it with [`status`].
pub fn begin_install(runtime: &tokio::runtime::Handle) -> Result<()> {
    if !SUPPORTED {
        bail!("There is no prebuilt runtime for this system.");
    }
    if JOB.running.swap(true, Ordering::AcqRel) {
        bail!("The runtime is already being installed.");
    }
    JOB.reset();
    runtime.spawn(async {
        match install(&JOB, MANIFEST_URL, &root()).await {
            Ok(()) => JOB.set(Phase::Done),
            Err(_) if JOB.cancelled() => JOB.set(Phase::Cancelled),
            Err(err) => {
                eprintln!("prism: could not install the H.264/AAC runtime: {err:#}");
                *JOB.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{err:#}"));
                JOB.set(Phase::Failed);
            }
        }
        JOB.running.store(false, Ordering::Release);
    });
    Ok(())
}

pub fn cancel_install() {
    JOB.cancel.store(true, Ordering::Release);
}

async fn install(job: &Job, manifest_url: &str, root: &Path) -> Result<()> {
    let manifest = fetch_manifest(manifest_url).await?;
    let name = manifest.dir_name();
    let ready = {
        let state = State::load(root);
        state.installed.as_ref().is_some_and(|i| i.dir == name && i.sha256.eq_ignore_ascii_case(&manifest.sha256)) && complete(&root.join(&name))
    };
    if !ready {
        fs::create_dir_all(root).with_context(|| format!("cannot create {}", root.display()))?;
        let needed = manifest.size_bytes.saturating_mul(4);
        if free_space(root).is_some_and(|free| free < needed) {
            bail!("There is not enough free disk space in {} ({} MB are needed).", root.display(), needed >> 20);
        }
        let part = root.join("download").join(format!("{}.zst", &manifest.sha256[..16]));
        download(job, &manifest, &part).await?;
        job.set(Phase::Unpack);
        let (unpack_root, unpack_manifest, archive) = (root.to_path_buf(), manifest.clone(), part.clone());
        tokio::task::spawn_blocking(move || unpack(&unpack_root, &unpack_manifest, &archive)).await.context("unpacking was interrupted")??;
        let _ = fs::remove_dir_all(root.join("download"));
    }
    job.set(Phase::Check);
    let installed = Installed { version: manifest.cef_version.clone(), dir: name, sha256: manifest.sha256.to_ascii_lowercase() };
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || activate(&root, installed)).await.context("the check was interrupted")?
}

fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is a valid C string and `stat` is plain data that statvfs fills.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut stat) != 0 {
            return None;
        }
        stat
    };
    Some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// Fetch the archive into `part`, holding it to the manifest's size and SHA-256.
async fn download(job: &Job, manifest: &Manifest, part: &Path) -> Result<()> {
    if let Some(dir) = part.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    job.set(Phase::Download);
    job.total.store(manifest.size_bytes, Ordering::Release);
    let result = download_to(job, manifest, part).await;
    if result.is_err() {
        let _ = fs::remove_file(part);
    }
    result
}

async fn download_to(job: &Job, manifest: &Manifest, part: &Path) -> Result<()> {
    let url = &manifest.url;
    let mut response = get(url).await?;
    if manifest.url.starts_with("https:") && response.url().scheme() != "https" {
        bail!("The runtime server sent Prism to an address without encryption.");
    }
    if let Some(len) = response.content_length().filter(|len| *len != manifest.size_bytes) {
        bail!("{url} is {len} bytes, but its manifest says {}.", manifest.size_bytes);
    }
    let mut file = File::create(part).with_context(|| format!("cannot write {}", part.display()))?;
    let (mut hash, mut got) = (Sha256::new(), 0u64);
    loop {
        if job.cancelled() {
            bail!("Cancelled.");
        }
        let chunk = match tokio::time::timeout(Duration::from_secs(30), response.chunk()).await {
            Err(_) => bail!("{url} stopped sending data."),
            Ok(chunk) => chunk.map_err(reqwest::Error::without_url).with_context(|| format!("The download of {url} was interrupted."))?,
        };
        let Some(chunk) = chunk else { break };
        got += chunk.len() as u64;
        if got > manifest.size_bytes {
            bail!("The runtime is larger than its manifest says.");
        }
        hash.update(&chunk);
        file.write_all(&chunk).with_context(|| format!("cannot write {}", part.display()))?;
        job.done.store(got, Ordering::Release);
    }
    if got != manifest.size_bytes {
        bail!("The download ended early ({got} of {} bytes).", manifest.size_bytes);
    }
    let sum: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if !sum.eq_ignore_ascii_case(&manifest.sha256) {
        bail!("The download does not match its checksum, so it was thrown away.");
    }
    file.flush().with_context(|| format!("cannot write {}", part.display()))
}

/// Unpack a verified archive into a new folder of its own and return it.
fn unpack(root: &Path, manifest: &Manifest, archive: &Path) -> Result<PathBuf> {
    let name = manifest.dir_name();
    let tmp = root.join(format!("{name}.partial"));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).with_context(|| format!("cannot create {}", tmp.display()))?;
    let result = (|| {
        let file = File::open(archive).with_context(|| format!("cannot read {}", archive.display()))?;
        extract(file, &tmp, MAX_UNPACKED, MAX_FILES)?;
        check_layout(&tmp)?;
        if !tmp.join("vk_swiftshader_icd.json").exists() {
            let icd = tmp.join("vk_swiftshader_icd.json");
            fs::write(&icd, SWIFTSHADER_ICD).with_context(|| format!("cannot write {}", icd.display()))?;
        }
        let mark = tmp.join(COMPLETE);
        fs::write(&mark, manifest.sha256.to_ascii_lowercase()).with_context(|| format!("cannot write {}", mark.display()))?;
        let dest = root.join(&name);
        let _ = fs::remove_dir_all(&dest);
        fs::rename(&tmp, &dest).with_context(|| format!("cannot put the runtime in {}", dest.display()))?;
        Ok(dest)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

/// Unpack a `.tar.zst` below `dest`. Only plain files and folders are accepted, with
/// names that stay inside `dest`, and only up to `max_bytes` and `max_files`.
fn extract(archive: impl Read, dest: &Path, max_bytes: u64, max_files: usize) -> Result<()> {
    let decoder = zstd::stream::read::Decoder::new(archive).context("The runtime is not a zstd archive.")?;
    let (mut files, mut bytes) = (0usize, 0u64);
    for entry in tar::Archive::new(decoder).entries().context("The runtime is not a tar archive.")? {
        let mut entry = entry.context("The runtime archive is damaged.")?;
        let kind = entry.header().entry_type();
        if matches!(kind, tar::EntryType::XGlobalHeader | tar::EntryType::XHeader) {
            continue;
        }
        let relative = clean_path(&entry.path().context("The runtime archive has an unreadable name.")?)?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        let target = dest.join(&relative);
        if kind.is_dir() {
            fs::create_dir_all(&target).with_context(|| format!("cannot create {}", target.display()))?;
        } else if kind.is_file() {
            files += 1;
            bytes = bytes.saturating_add(entry.size());
            if files > max_files || bytes > max_bytes {
                bail!("The runtime archive is larger than expected.");
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
            }
            // Never setuid, never writable by others, whatever the archive says.
            let mode = if entry.header().mode().unwrap_or(0o644) & 0o111 != 0 { 0o755 } else { 0o644 };
            let mut out = OpenOptions::new().write(true).create_new(true).mode(mode).open(&target)
                .with_context(|| format!("cannot create {}", target.display()))?;
            io::copy(&mut entry, &mut out).with_context(|| format!("cannot write {}", target.display()))?;
        } else {
            bail!("The runtime archive has {} that is not a plain file ({kind:?}).", relative.display());
        }
    }
    Ok(())
}

/// The path without `./`; anything that could leave the folder is refused.
fn clean_path(path: &Path) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => {}
            _ => bail!("The runtime archive has a name that leaves its folder: {}", path.display()),
        }
    }
    Ok(clean)
}

/// Make the unpacked runtime the one to use: the copy of Prism beside it has to work.
fn activate(root: &Path, installed: Installed) -> Result<()> {
    let real = real_exe().map_or_else(std::env::current_exe, Ok).context("cannot find the Prism executable")?;
    let dir = root.join(&installed.dir);
    let mut state = State::load(root);
    ensure_copy(&dir, &real, &mut state)?;
    if let Err(err) = verify(&dir.join(COPY), &dir) {
        // Keep the files out of the way of the next try, unless this very process runs from them.
        if active().as_deref() != Some(dir.as_path()) {
            let _ = fs::remove_dir_all(&dir);
        }
        return Err(err);
    }
    state.verified_lib_stamp = stamp(&dir.join("libcef.so")).ok();
    state.installed = Some(installed);
    state.enabled = true;
    state.verified = true;
    state.starting = None;
    state.failure = None;
    state.save(root)?;
    forget_unused(root, &state);
    Ok(())
}

/// Switch the installed runtime on or off; the change applies from the next start.
pub fn set_enabled(on: bool) -> Result<()> {
    let root = root();
    let mut state = State::load(&root);
    if !on {
        state.enabled = false;
        state.failure = None;
        return state.save(&root);
    }
    let installed = state.installed.clone().filter(|i| complete(&root.join(&i.dir))).context("No runtime is installed.")?;
    activate(&root, installed)
}

/// Throw the installed runtime away. A running Prism keeps what it has loaded.
pub fn remove() -> Result<()> {
    let root = root();
    let mut state = State::load(&root);
    state.enabled = false;
    state.installed = None;
    state.copied_stamp = None;
    state.verified = false;
    state.verified_lib_stamp = None;
    state.starting = None;
    state.failure = None;
    state.save(&root)?;
    let running = active();
    for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
        if entry.path().is_dir() && running.as_deref() != Some(entry.path().as_path()) {
            fs::remove_dir_all(entry.path()).with_context(|| format!("cannot delete {}", entry.path().display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "https://koon-os.duckdns.org/prism/cef/cef-158.0.6-linux-x64.tar.zst";

    fn manifest() -> Manifest {
        Manifest {
            cef_version: format!("{COMPILED}+g23f1736+chromium-158.0.8127.89"),
            url: GOOD.into(),
            sha256: "285a4f49e58c4995480fbd5271bd072d275045d371b2130dded30dd1edc71ff2".into(),
            size_bytes: 128_354_361,
        }
    }

    #[test]
    fn the_published_manifest_is_accepted() {
        let m: Manifest = serde_json::from_str(&format!(
            r#"{{"cef_version": "{COMPILED}+g23f1736+chromium-158.0.8127.89", "url": "{GOOD}",
                "sha256": "285a4f49e58c4995480fbd5271bd072d275045d371b2130dded30dd1edc71ff2", "size_bytes": 128354361}}"#
        ))
        .unwrap();
        assert_eq!(m, manifest());
        assert!(m.check(MANIFEST_URL).is_ok());
        assert_eq!(m.release(), COMPILED);
        assert_eq!(m.dir_name(), format!("{COMPILED}-285a4f49"));
    }

    #[test]
    fn a_manifest_for_another_cef_or_host_is_refused() {
        let refused = |change: &dyn Fn(&mut Manifest)| {
            let mut m = manifest();
            change(&mut m);
            assert!(m.check(MANIFEST_URL).is_err(), "{m:?}");
        };
        refused(&|m| m.cef_version = "157.0.1+gabc+chromium-157.0.1".into());
        refused(&|m| m.cef_version = "158.0.60+gabc+chromium-158.0.1".into());
        refused(&|m| m.cef_version = format!("{COMPILED}+g1/../../x"));
        refused(&|m| m.url = GOOD.replace("https", "http"));
        refused(&|m| m.url = "https://evil.example/prism/cef/x.tar.zst".into());
        refused(&|m| m.url = "https://koon-os.duckdns.org.evil.example/x".into());
        refused(&|m| m.url = "file:///etc/passwd".into());
        refused(&|m| m.url = "not a url".into());
        refused(&|m| m.sha256 = "abc".into());
        refused(&|m| m.sha256 = "z".repeat(64));
        refused(&|m| m.size_bytes = 0);
        refused(&|m| m.size_bytes = MAX_DOWNLOAD + 1);
    }

    fn header(name: &[u8], kind: tar::EntryType, size: u64, mode: u32) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        // Written as bytes: the builder's own setters refuse the names these tests need.
        header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(mode);
        header.set_cksum();
        header
    }

    fn archive(entries: &[(&[u8], tar::EntryType, &[u8], u32)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, kind, data, mode) in entries {
            builder.append(&header(name, *kind, data.len() as u64, *mode), *data).unwrap();
        }
        zstd::encode_all(builder.into_inner().unwrap().as_slice(), 3).unwrap()
    }

    #[test]
    fn a_runtime_archive_is_unpacked_with_safe_modes() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = archive(&[
            (b"./", tar::EntryType::Directory, b"", 0o755),
            (b"./libcef.so", tar::EntryType::Regular, b"lib", 0o4777),
            (b"./locales/", tar::EntryType::Directory, b"", 0o755),
            (b"./locales/en-US.pak", tar::EntryType::Regular, b"pak", 0o666),
        ]);
        extract(bytes.as_slice(), dir.path(), 1 << 20, 10).unwrap();
        let mode = |p: &str| fs::metadata(dir.path().join(p)).unwrap().mode() & 0o7777;
        assert_eq!(fs::read(dir.path().join("libcef.so")).unwrap(), b"lib");
        assert_eq!((mode("libcef.so"), mode("locales/en-US.pak")), (0o755, 0o644));
    }

    #[test]
    fn an_archive_cannot_reach_outside_its_folder_or_hold_links() {
        for (name, kind) in [
            (&b"../escape"[..], tar::EntryType::Regular),
            (b"a/../../escape", tar::EntryType::Regular),
            (b"/etc/escape", tar::EntryType::Regular),
            (b"link", tar::EntryType::Symlink),
            (b"hard", tar::EntryType::Link),
            (b"fifo", tar::EntryType::Fifo),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let inner = dir.path().join("inner");
            fs::create_dir(&inner).unwrap();
            let bytes = archive(&[(name, kind, b"", 0o644)]);
            assert!(extract(bytes.as_slice(), &inner, 1 << 20, 10).is_err(), "{}", String::from_utf8_lossy(name));
            assert!(!dir.path().join("escape").exists() && !dir.path().join("etc").exists());
        }
    }

    #[test]
    fn an_archive_over_the_limits_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let big = archive(&[(b"a", tar::EntryType::Regular, &[0u8; 100], 0o644)]);
        assert!(extract(big.as_slice(), dir.path(), 99, 10).is_err());
        let many = archive(&[(b"a", tar::EntryType::Regular, b"x", 0o644), (b"b", tar::EntryType::Regular, b"x", 0o644)]);
        assert!(extract(many.as_slice(), dir.path(), 1 << 20, 1).is_err());
        assert!(extract(&b"not zstd at all"[..], dir.path(), 1 << 20, 10).is_err());
    }

    #[test]
    fn a_runtime_needs_the_files_chromium_loads() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check_layout(dir.path()).is_err());
        for name in REQUIRED {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        assert!(check_layout(dir.path()).is_err(), "no locales yet");
        fs::create_dir(dir.path().join("locales")).unwrap();
        assert!(check_layout(dir.path()).is_ok());
        assert!(!complete(dir.path()), "not marked complete");
        fs::write(dir.path().join(COMPLETE), "x").unwrap();
        assert!(complete(dir.path()));
        fs::write(dir.path().join("icudtl.dat"), b"").unwrap();
        assert!(check_layout(dir.path()).is_err(), "an empty file does not count");
    }

    /// An HTTP server that answers every request with `body`.
    async fn serve(body: Vec<u8>) -> String {
        serve_as("200 OK", "application/octet-stream", body).await
    }

    async fn serve_as(status: &'static str, kind: &'static str, body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 2048];
                    let _ = socket.read(&mut request).await;
                    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        format!("http://{address}/runtime.tar.zst")
    }

    fn sha(data: &[u8]) -> String {
        Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn offered(url: String, data: &[u8]) -> Manifest {
        Manifest { url, sha256: sha(data), size_bytes: data.len() as u64, ..manifest() }
    }

    #[tokio::test]
    async fn a_download_that_matches_is_kept() {
        let data = vec![7u8; 300_000];
        let m = offered(serve(data.clone()).await, &data);
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("dl/runtime.zst");
        let job = Job::new();
        download(&job, &m, &part).await.unwrap();
        assert_eq!(fs::read(&part).unwrap(), data);
        assert_eq!((job.done.load(Ordering::Acquire), job.total.load(Ordering::Acquire)), (300_000, 300_000));
    }

    #[tokio::test]
    async fn a_download_that_does_not_match_is_thrown_away() {
        let data = vec![7u8; 5_000];
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("runtime.zst");
        let url = serve(data.clone()).await;

        let wrong_sum = Manifest { sha256: sha(b"something else"), ..offered(url.clone(), &data) };
        let err = download(&Job::new(), &wrong_sum, &part).await.unwrap_err();
        assert!(format!("{err:#}").contains("checksum"), "{err:#}");
        assert!(!part.exists());

        for wrong_size in [data.len() as u64 - 1, data.len() as u64 + 1] {
            let m = Manifest { size_bytes: wrong_size, ..offered(url.clone(), &data) };
            assert!(download(&Job::new(), &m, &part).await.is_err());
            assert!(!part.exists());
        }
    }

    #[tokio::test]
    async fn a_server_that_does_not_deliver_is_named_with_its_status() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("runtime.zst");
        for (status, kind, expected) in [
            ("404 Not Found", "text/plain", "HTTP status 404 Not Found"),
            ("503 Service Unavailable", "text/html", "HTTP status 503 Service Unavailable"),
            // The single-page-app fallback that hid a missing archive behind a 200.
            ("200 OK", "text/html; charset=utf-8", "web page (HTTP status 200 OK)"),
        ] {
            let url = serve_as(status, kind, b"<!doctype html>".to_vec()).await;
            let m = offered(url.clone(), b"the real archive");
            for err in [download(&Job::new(), &m, &part).await.unwrap_err(), fetch_manifest(&url).await.unwrap_err()] {
                let text = format!("{err:#}");
                assert!(text.contains(expected) && text.contains(&url), "{text}");
            }
            assert!(!part.exists());
        }
    }

    #[tokio::test]
    async fn a_target_that_cannot_be_written_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-folder");
        fs::write(&file, b"").unwrap();
        let part = file.join("runtime.zst");
        let m = offered(serve(b"data".to_vec()).await, b"data");
        let err = format!("{:#}", download(&Job::new(), &m, &part).await.unwrap_err());
        assert!(err.contains(&file.display().to_string()), "{err}");
        let err = format!("{:#}", State::default().save(&file).unwrap_err());
        assert!(err.contains(&file.display().to_string()), "{err}");
    }

    #[test]
    fn the_runtime_is_installed_in_prisms_data_folder() {
        assert_eq!(root(), profiles::data_root().join("cef-runtime"));
        if let Some(data) = dirs::data_dir() {
            assert!(root().is_absolute() && root().starts_with(data.join("prism")));
        }
    }

    /// Run after uploading a runtime: `cargo test published_runtime -- --ignored`.
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn the_published_runtime_is_there() {
        let manifest = fetch_manifest(MANIFEST_URL).await.unwrap();
        let response = get(&manifest.url).await.unwrap_or_else(|err| panic!("{err:#}"));
        assert_eq!(response.content_length(), Some(manifest.size_bytes), "{}", manifest.url);
    }

    #[tokio::test]
    async fn a_cancelled_download_leaves_nothing() {
        let data = vec![1u8; 10_000];
        let m = offered(serve(data.clone()).await, &data);
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("runtime.zst");
        let job = Job::new();
        job.cancel.store(true, Ordering::Release);
        assert!(download(&job, &m, &part).await.is_err());
        assert!(!part.exists());
    }

    #[test]
    fn unpacking_installs_a_whole_runtime_or_nothing() {
        let root = tempfile::tempdir().unwrap();
        let mut entries: Vec<(&[u8], tar::EntryType, &[u8], u32)> =
            REQUIRED.iter().map(|n| (n.as_bytes(), tar::EntryType::Regular, &b"data"[..], 0o644)).collect();
        entries.push((b"locales/", tar::EntryType::Directory, b"", 0o755));
        entries.push((b"locales/en-US.pak", tar::EntryType::Regular, b"pak", 0o644));
        let good = archive(&entries);
        let m = offered(GOOD.into(), &good);
        let file = root.path().join("good.zst");
        fs::write(&file, &good).unwrap();
        let dir = unpack(root.path(), &m, &file).unwrap();
        assert!(complete(&dir));
        assert!(dir.join("vk_swiftshader_icd.json").is_file());
        assert!(!root.path().join(format!("{}.partial", m.dir_name())).exists());

        // An archive without libcef.so installs nothing, and leaves no half-made folder.
        let bad = archive(&[(b"resources.pak", tar::EntryType::Regular, b"x", 0o644)]);
        let other = Manifest { sha256: sha(&bad), ..m.clone() };
        let file = root.path().join("bad.zst");
        fs::write(&file, &bad).unwrap();
        assert!(unpack(root.path(), &other, &file).is_err());
        assert!(!root.path().join(other.dir_name()).exists());
        assert!(!root.path().join(format!("{}.partial", other.dir_name())).exists());
    }

    #[test]
    fn a_start_that_never_finished_switches_the_runtime_off() {
        let root = tempfile::tempdir().unwrap();
        let mut state = State { enabled: true, ..State::default() };
        state.save(root.path()).unwrap();
        assert!(State::load(root.path()).enabled);

        // A process that is gone and never said it started.
        let mut gone = Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        state.starting = Some(gone.id());
        let err = prepare(root.path(), &mut state, Path::new("/nonexistent")).unwrap_err();
        assert!(format!("{err:#}").contains("stopped while it started"), "{err:#}");

        // One that is still starting is not a failure; with nothing installed there is simply nothing to run.
        state.starting = Some(1);
        let err = prepare(root.path(), &mut state, Path::new("/nonexistent")).unwrap_err();
        assert!(format!("{err:#}").contains("gone or incomplete"), "{err:#}");

        // A runtime for another CEF release than this Prism was built for is not used.
        let dir = root.path().join("old");
        fs::create_dir_all(dir.join("locales")).unwrap();
        for name in REQUIRED {
            fs::write(dir.join(name), b"x").unwrap();
        }
        fs::write(dir.join(COMPLETE), "x").unwrap();
        state.installed = Some(Installed { version: "150.0.1+gabc+chromium-150.0.1".into(), dir: "old".into(), sha256: "x".into() });
        state.starting = None;
        let err = prepare(root.path(), &mut state, Path::new("/nonexistent")).unwrap_err();
        assert!(format!("{err:#}").contains("needs CEF"), "{err:#}");

        state.disable("because");
        assert!(!state.enabled && state.failure.as_deref() == Some("because"));
    }

    /// Replace `path` the way a package manager does: a new file renamed over the old one.
    fn install(path: &Path, content: &[u8], mtime: std::time::SystemTime) {
        use std::os::unix::fs::PermissionsExt;
        let tmp = path.with_extension("installing");
        fs::write(&tmp, content).unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
        File::options().write(true).open(&tmp).unwrap().set_modified(mtime).unwrap();
        fs::rename(&tmp, path).unwrap();
    }

    #[test]
    fn the_copy_of_prism_follows_an_upgrade() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (real, dir) = (tmp.path().join("prism-real"), tmp.path().join("runtime"));
        fs::create_dir(&dir).unwrap();
        let built = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        install(&real, b"prism 0.1.3", built);

        let mut state = State::default();
        ensure_copy(&dir, &real, &mut state).unwrap();
        let copy = dir.join(COPY);
        assert_eq!(fs::read(&copy).unwrap(), b"prism 0.1.3");
        assert_eq!(fs::metadata(&copy).unwrap().permissions().mode() & 0o111, 0o111, "the copy must stay executable");
        assert!(!state.verified, "a new copy has to pass --version again");

        // Nothing changed: the copy is left alone and its verdict stands.
        let inode = fs::metadata(&copy).unwrap().ino();
        state.verified = true;
        ensure_copy(&dir, &real, &mut state).unwrap();
        assert!(state.verified);
        assert_eq!(fs::metadata(&copy).unwrap().ino(), inode);

        // 0.1.3 -> 0.1.4: same size, same mtime (a package that keeps the build time), other bytes.
        let old = stamp(&real).unwrap();
        install(&real, b"prism 0.1.4", built);
        let new = stamp(&real).unwrap();
        assert_eq!((old.size, old.mtime), (new.size, new.mtime), "size and mtime alone cannot tell these apart");
        assert_ne!(old, new);
        ensure_copy(&dir, &real, &mut state).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"prism 0.1.4");
        assert_eq!(state.copied_stamp, Some(new));
        assert!(!state.verified);

        // A bigger, newer build.
        install(&real, b"prism 0.1.10 and more", built + Duration::from_secs(60));
        ensure_copy(&dir, &real, &mut state).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"prism 0.1.10 and more");

        // A copy that was cut short or lost is made again although Prism did not change.
        fs::write(&copy, b"prism 0.1").unwrap();
        state.verified = true;
        ensure_copy(&dir, &real, &mut state).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"prism 0.1.10 and more");
        assert!(!state.verified);
        fs::remove_file(&copy).unwrap();
        ensure_copy(&dir, &real, &mut state).unwrap();
        assert!(copy.is_file());

        // Only the copy is touched, nothing is left half done, and a failure keeps the old copy.
        let names = |dir: &Path| fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(names(&dir), [COPY]);
        let kept = state.copied_stamp;
        fs::remove_file(&real).unwrap();
        assert!(ensure_copy(&dir, &real, &mut state).is_err());
        assert_eq!(state.copied_stamp, kept);
        assert_eq!(fs::read(&copy).unwrap(), b"prism 0.1.10 and more");
    }

    #[test]
    fn leftovers_of_a_dead_copy_are_swept_but_a_running_one_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let (real, dir) = (tmp.path().join("prism-real"), tmp.path().join("runtime"));
        fs::create_dir(&dir).unwrap();
        fs::write(&real, b"prism").unwrap();
        let mut gone = Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let (dead, alive_one) = (dir.join(format!("{COPY}{TEMP}{}", gone.id())), dir.join(format!("{COPY}{TEMP}1")));
        fs::write(&dead, b"half").unwrap();
        fs::write(&alive_one, b"being written by another profile").unwrap();
        ensure_copy(&dir, &real, &mut State::default()).unwrap();
        assert!(!dead.exists());
        assert!(alive_one.exists());
        assert_eq!(fs::read(dir.join(COPY)).unwrap(), b"prism");
    }

    #[test]
    fn only_unused_runtime_folders_are_deleted() {
        let root = tempfile::tempdir().unwrap();
        for name in ["158.0.6-aaaaaaaa", "158.0.5-bbbbbbbb", "158.0.6-cccccccc.partial", "download"] {
            fs::create_dir_all(root.path().join(name)).unwrap();
        }
        fs::write(root.path().join("state.json"), "{}").unwrap();
        let state = State { installed: Some(Installed { version: "v".into(), dir: "158.0.6-aaaaaaaa".into(), sha256: "x".into() }), ..State::default() };
        forget_unused(root.path(), &state);
        let mut left: Vec<_> = fs::read_dir(root.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["158.0.6-aaaaaaaa", "state.json"]);
    }
}

#[cfg(test)]
mod status_tests {
    #[test]
    fn the_status_is_json_the_settings_page_can_read() {
        let value = serde_json::to_value(super::status()).unwrap();
        assert_eq!(value["job"]["phase"], "idle");
        assert_eq!(value["needs"], super::COMPILED);
        assert_eq!(value["host"], "koon-os.duckdns.org");
        println!("{value}");
    }
}
