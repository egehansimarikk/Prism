//! One-click import from other browsers on this computer.
//!
//! [`detect`] only looks for profile folders; nothing is read until the user
//! asks for an import. Databases are copied first, because a running browser
//! keeps them locked. The other browser's files are never changed.

pub mod chromium;
pub mod firefox;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::storage::db::{BOOKMARKS_BAR, Database};
use crate::vault::{Login, Vault};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Firefox,
    Chromium,
}

/// A browser profile found on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Source {
    /// Derived from the profile folder, so it names the same profile on every
    /// scan; what the UI sends back.
    pub id: String,
    pub browser: String,
    pub profile: String,
    pub family: Family,
    #[serde(skip)]
    pub path: PathBuf,
    /// Keyring `application` attribute of a Chromium-family browser.
    #[serde(skip)]
    pub keyring: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default)]
pub struct Wanted {
    pub bookmarks: bool,
    pub history: bool,
    pub passwords: bool,
    pub tabs: bool,
}

impl Default for Wanted {
    fn default() -> Self {
        Self { bookmarks: true, history: true, passwords: true, tabs: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub title: String,
    pub url: String,
    pub folder: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visit {
    pub title: String,
    pub url: String,
    pub visits: i64,
    /// Unix seconds.
    pub last: i64,
}

/// Everything read from another browser.
#[derive(Debug, Default)]
pub struct Harvest {
    /// Which kind of browser this came from; set by [`harvest`].
    pub family: Option<Family>,
    pub bookmarks: Vec<Page>,
    pub history: Vec<Visit>,
    pub logins: Vec<Login>,
    pub tabs: Vec<String>,
    /// Passwords that exist but could not be decrypted.
    pub unreadable: usize,
    pub notes: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub bookmarks: usize,
    pub history: usize,
    pub passwords: usize,
    pub tabs: Vec<String>,
    pub notes: Vec<String>,
}

pub fn detect() -> Vec<Source> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    let config = config_dir(&home, std::env::var_os("XDG_CONFIG_HOME"));
    detect_with(&home, &config)
}

/// Look below `home` with the default `~/.config`.
#[cfg(test)]
fn detect_in(home: &Path) -> Vec<Source> {
    detect_with(home, &home.join(".config"))
}

/// `$XDG_CONFIG_HOME`, or `~/.config` when it is unset, empty or not absolute
/// (the XDG rule). Native Chromium-family browsers keep their data there.
fn config_dir(home: &Path, xdg: Option<std::ffi::OsString>) -> PathBuf {
    xdg.map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config"))
}

fn detect_with(home: &Path, config: &Path) -> Vec<Source> {
    let mut found = firefox::detect(home);
    found.extend(chromium::detect(home, config));
    for source in &mut found {
        source.id = source_id(&source.path);
    }
    // Two roots that are one folder (a symlink) are one profile.
    let mut seen = HashSet::new();
    found.retain(|source| seen.insert(source.id.clone()));
    found
}

/// 16 hex digits of the SHA-256 of the canonical profile path.
fn source_id(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Sha256::digest(path.as_os_str().as_bytes())[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Read everything wanted from `source`. Slow; needs no access to Prism's own data.
pub fn harvest(source: &Source, wanted: Wanted) -> Harvest {
    let mut harvest = match source.family {
        Family::Firefox => firefox::read(&source.path, wanted),
        Family::Chromium => chromium::read(&source.path, &source.keyring, wanted),
    };
    harvest.family = Some(source.family);
    harvest
}

/// Merge a harvest into the open profile.
pub fn store(mut harvest: Harvest, db: &Database, vault: &Vault) -> Result<Report> {
    let web = |url: &str| url.starts_with("http://") || url.starts_with("https://");
    let mut report = Report::default();
    db.transaction(|db| {
        for page in harvest.bookmarks.iter().filter(|p| web(&p.url)) {
            if !db.is_bookmarked(&page.url)? {
                let title = if page.title.trim().is_empty() { &page.url } else { &page.title };
                db.add_bookmark(title, &page.url, if page.folder.is_empty() { BOOKMARKS_BAR } else { &page.folder })?;
                report.bookmarks += 1;
            }
        }
        for visit in harvest.history.iter().filter(|v| web(&v.url)) {
            db.import_visit(&visit.url, &visit.title, visit.visits, visit.last)?;
            report.history += 1;
        }
        Ok(())
    })?;
    match vault.import(db, &harvest.logins) {
        Ok(added) => report.passwords = added,
        Err(err) => harvest.notes.push(format!("Passwords were not imported: {err:#}")),
    }
    if harvest.unreadable > 0 {
        // The reason differs: a Chromium password is sealed under a key that
        // comes from the keyring, a Firefox one under the profile's key4.db.
        let why = match harvest.family {
            Some(Family::Chromium) => " with the key from the desktop keyring or the browser's built-in keys",
            Some(Family::Firefox) => " with the key in key4.db",
            None => "",
        };
        harvest.notes.push(format!("{} saved passwords could not be decrypted{why}.", harvest.unreadable));
    }
    report.tabs = harvest.tabs.into_iter().filter(|u| web(u)).take(100).collect();
    report.notes = harvest.notes;
    Ok(report)
}

/// A private copy of a database another program may have open.
pub(crate) struct Snapshot {
    // Field order matters: fields drop in declaration order, so `conn` must
    // stay before `_dir`. The connection has to close before the directory
    // holding its files (and its -wal/-shm) is deleted.
    pub conn: Connection,
    _dir: TempDir,
}

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TEMP_PREFIX: &str = "prism-import-";
/// A snapshot folder this old was left behind by a crash or a kill.
const STALE_AFTER: Duration = Duration::from_secs(10 * 60);
/// Extra attempts when the database changes while it is being copied.
const RETRIES: usize = 2;

/// Remove `prism-import-*` folders in `tmp` that are older than `max_age`.
fn sweep_stale(tmp: &Path, max_age: Duration) {
    for entry in std::fs::read_dir(tmp).into_iter().flatten().flatten() {
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
        let old = meta.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age >= max_age);
        if meta.file_type().is_dir() && old && entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Size and modification time of the database, its -wal and its -shm. The
/// -shm is memory-mapped by whoever has the database open, so its time moves
/// without any change to the data; only its size is compared.
fn stamps(path: &Path) -> [Option<(u64, Option<SystemTime>)>; 3] {
    let stamp = |path: PathBuf, time: bool| {
        std::fs::metadata(path).ok().map(|m| (m.len(), if time { m.modified().ok() } else { None }))
    };
    [stamp(path.to_path_buf(), true), stamp(sidecar(path, "-wal"), true), stamp(sidecar(path, "-shm"), false)]
}

/// Copy `path` and its -wal/-shm into a private folder and open the copy.
///
/// The copy is not atomic, so the files are measured before and after and the
/// copy is repeated (up to [`RETRIES`] times) if they moved. A browser that
/// keeps writing can still win; that and sidecars that cannot be copied are
/// reported in `notes`, because recent rows may then be missing.
pub(crate) fn snapshot(path: &Path, notes: &mut Vec<String>) -> Result<Snapshot> {
    use std::os::unix::fs::DirBuilderExt;
    let tmp = std::env::temp_dir();
    sweep_stale(&tmp, STALE_AFTER);
    let unique = crate::vault::random::<8>()?.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let dir = TempDir(tmp.join(format!("{TEMP_PREFIX}{unique}")));
    std::fs::DirBuilder::new().mode(0o700).create(&dir.0)?;
    let copy = dir.0.join("db");
    let what = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for attempt in 0..=RETRIES {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(sidecar(&copy, suffix));
        }
        let before = stamps(path);
        std::fs::copy(path, &copy).with_context(|| format!("cannot read {}", path.display()))?;
        let (mut vanished, mut problems) = (false, Vec::new());
        for (suffix, stamp) in [("-wal", &before[1]), ("-shm", &before[2])] {
            if stamp.is_none() {
                continue;
            }
            match std::fs::copy(sidecar(path, suffix), sidecar(&copy, suffix)) {
                Ok(_) => {}
                // Closed and merged into the database in the meantime.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => vanished = true,
                Err(err) => problems.push(format!("{what}{suffix} could not be copied ({err}); the newest entries may be missing.")),
            }
        }
        let steady = !vanished && stamps(path) == before;
        if steady || attempt == RETRIES {
            if !steady {
                notes.push(format!("{what} kept changing while it was copied; the newest entries may be missing."));
            }
            notes.extend(problems);
            break;
        }
    }
    let conn = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    Ok(Snapshot { conn, _dir: dir })
}

/// Keep going when one kind of data cannot be read, and say so.
pub(crate) fn part<T: Default>(notes: &mut Vec<String>, what: &str, result: Result<T>) -> T {
    result.unwrap_or_else(|err| {
        notes.push(format!("{what} could not be read: {err:#}"));
        T::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harvest_is_merged_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let vault = Vault::in_file(dir.path(), &db);
        db.add_bookmark("Old", "https://a.test/", "Mine").unwrap();
        let page = |u: &str| Page { title: String::new(), url: u.into(), folder: String::new() };
        let harvest = Harvest {
            family: Some(Family::Chromium),
            bookmarks: vec![page("https://a.test/"), page("https://b.test/"), page("javascript:alert(1)")],
            history: vec![Visit { title: "B".into(), url: "https://b.test/".into(), visits: 3, last: 10 }],
            logins: vec![Login { origin: "https://b.test".into(), username: "u".into(), password: "p".into() }],
            tabs: vec!["https://b.test/".into(), "about:config".into()],
            unreadable: 2,
            notes: vec![],
        };
        let report = store(harvest, &db, &vault).unwrap();
        assert_eq!((report.bookmarks, report.history, report.passwords, report.tabs.len()), (1, 1, 1, 1));
        assert!(report.notes[0].starts_with("2 saved passwords") && !report.notes[0].contains("primary"), "{:?}", report.notes);
        assert_eq!(db.list_bookmarks("a.test").unwrap()[0].folder, "Mine");
    }

    #[test]
    fn ids_follow_the_profile_not_its_position() {
        let home = tempfile::tempdir().unwrap();
        let make = |root: &str, name: &str| {
            let dir = home.path().join(root).join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("Preferences"), "{}").unwrap();
            std::fs::write(dir.join("Bookmarks"), "{}").unwrap();
        };
        make(".config/chromium", "Default");
        let first = detect_in(home.path());
        let chromium = first[0].id.clone();
        assert_eq!(chromium.len(), 16);
        // Another profile appearing earlier in the list must not move the id.
        make(".config/google-chrome", "Default");
        let second = detect_in(home.path());
        assert_eq!(second.len(), 2);
        assert_ne!(second[0].id, second[1].id);
        assert_eq!(second.iter().find(|s| s.browser == "Chromium").unwrap().id, chromium);
    }

    #[test]
    fn a_snapshot_includes_the_wal_of_an_open_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("places.sqlite");
        let live = Connection::open(&path).unwrap();
        live.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; CREATE TABLE t (a); INSERT INTO t VALUES (1);").unwrap();
        live.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO t VALUES (2), (3);").unwrap();
        assert!(std::fs::metadata(sidecar(&path, "-wal")).unwrap().len() > 0, "the rows must live in the WAL only");
        let mut notes = Vec::new();
        let copy = snapshot(&path, &mut notes).unwrap();
        let count: i64 = copy.conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 3);
        assert!(notes.is_empty(), "{notes:?}");
        let folder = copy._dir.0.clone();
        drop(copy);
        assert!(!folder.exists(), "the copy is removed when the snapshot is dropped");
        assert!(snapshot(&dir.path().join("missing"), &mut notes).is_err());
    }

    #[test]
    fn stale_snapshot_folders_are_swept() {
        let tmp = tempfile::tempdir().unwrap();
        let make = |name: &str| std::fs::create_dir(tmp.path().join(name)).unwrap();
        make("prism-import-old");
        make("unrelated");
        std::fs::write(tmp.path().join("prism-import-file"), "").unwrap();
        // Nothing is old enough yet.
        sweep_stale(tmp.path(), Duration::from_secs(600));
        assert!(tmp.path().join("prism-import-old").exists());
        std::thread::sleep(Duration::from_millis(20));
        sweep_stale(tmp.path(), Duration::from_millis(10));
        assert!(!tmp.path().join("prism-import-old").exists());
        assert!(tmp.path().join("unrelated").exists() && tmp.path().join("prism-import-file").exists());
    }

    #[test]
    fn the_config_folder_follows_xdg_with_a_fallback() {
        let home = Path::new("/home/me");
        let config = |xdg: Option<&str>| config_dir(home, xdg.map(Into::into));
        assert_eq!(config(None), Path::new("/home/me/.config"));
        assert_eq!(config(Some("")), Path::new("/home/me/.config"));
        assert_eq!(config(Some("relative/dir")), Path::new("/home/me/.config"));
        assert_eq!(config(Some("/data/cfg")), Path::new("/data/cfg"));
    }

    #[test]
    fn one_folder_reached_by_two_roots_is_one_source() {
        let home = tempfile::tempdir().unwrap();
        let real = home.path().join(".config/chromium/Default");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("Preferences"), "{}").unwrap();
        std::fs::write(real.join("Bookmarks"), "{}").unwrap();
        // ungoogled-chromium installed natively shares Chromium's folder; a symlink stands in for that.
        std::os::unix::fs::symlink(home.path().join(".config/chromium"), home.path().join(".config/google-chrome")).unwrap();
        let found = detect_in(home.path());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].id, source_id(&real));
    }

    #[test]
    fn nothing_is_found_in_an_empty_home() {
        assert!(detect_in(tempfile::tempdir().unwrap().path()).is_empty());
    }
}
