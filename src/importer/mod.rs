//! One-click import from other browsers on this computer.
//!
//! [`detect`] only looks for profile folders; nothing is read until the user
//! asks for an import. Databases are copied first, because a running browser
//! keeps them locked. The other browser's files are never changed.

pub mod chromium;
pub mod firefox;

use std::path::{Path, PathBuf};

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
    /// Stable within one run; what the UI sends back.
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
    dirs::home_dir().map(|home| detect_in(&home)).unwrap_or_default()
}

pub fn detect_in(home: &Path) -> Vec<Source> {
    let mut found = firefox::detect(home);
    found.extend(chromium::detect(home));
    for (index, source) in found.iter_mut().enumerate() {
        source.id = index.to_string();
    }
    found
}

/// Read everything wanted from `source`. Slow; needs no access to Prism's own data.
pub fn harvest(source: &Source, wanted: Wanted) -> Harvest {
    match source.family {
        Family::Firefox => firefox::read(&source.path, wanted),
        Family::Chromium => chromium::read(&source.path, &source.keyring, wanted),
    }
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
        harvest.notes.push(format!(
            "{} saved passwords could not be decrypted (locked keyring or primary password).",
            harvest.unreadable
        ));
    }
    report.tabs = harvest.tabs.into_iter().filter(|u| web(u)).take(100).collect();
    report.notes = harvest.notes;
    Ok(report)
}

/// A private read-only copy of a database another program may have open.
pub(crate) struct Snapshot {
    pub conn: Connection,
    _dir: TempDir,
}

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn snapshot(path: &Path) -> Result<Snapshot> {
    use std::os::unix::fs::DirBuilderExt;
    let unique = crate::vault::random::<8>()?.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let dir = TempDir(std::env::temp_dir().join(format!("prism-import-{unique}")));
    std::fs::DirBuilder::new().mode(0o700).create(&dir.0)?;
    let copy = dir.0.join("db");
    std::fs::copy(path, &copy).with_context(|| format!("cannot read {}", path.display()))?;
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", path.display()));
        if side.exists() {
            let _ = std::fs::copy(side, dir.0.join(format!("db{suffix}")));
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
            bookmarks: vec![page("https://a.test/"), page("https://b.test/"), page("javascript:alert(1)")],
            history: vec![Visit { title: "B".into(), url: "https://b.test/".into(), visits: 3, last: 10 }],
            logins: vec![Login { origin: "https://b.test".into(), username: "u".into(), password: "p".into() }],
            tabs: vec!["https://b.test/".into(), "about:config".into()],
            unreadable: 2,
            notes: vec![],
        };
        let report = store(harvest, &db, &vault).unwrap();
        assert_eq!((report.bookmarks, report.history, report.passwords, report.tabs.len()), (1, 1, 1, 1));
        assert!(report.notes[0].starts_with("2 saved passwords"));
        assert_eq!(db.list_bookmarks("a.test").unwrap()[0].folder, "Mine");
    }

    #[test]
    fn nothing_is_found_in_an_empty_home() {
        assert!(detect_in(tempfile::tempdir().unwrap().path()).is_empty());
    }
}
