//! SQLite browser database (`~/.local/share/prism/prism.db`): history,
//! bookmarks, downloads and per-site permissions (userscript tables: `extensions_db.rs`).
//!
//! All access happens on the UI thread; every query here is an indexed
//! lookup or a short bounded scan, well under a frame.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

pub const BOOKMARKS_BAR: &str = "Bookmarks Bar";

/// 4: New Tab shortcuts (`newtab_pins`, `newtab_hidden`).
/// 3: filter lists, the pause-blocking list and container extensions (`filters_db`).
/// 2: userscripts and user styles (`extensions`, `extension_values`).
const SCHEMA_VERSION: i64 = 4;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS history (
    id              INTEGER PRIMARY KEY,
    url             TEXT    NOT NULL UNIQUE,
    title           TEXT    NOT NULL DEFAULT '',
    visit_count     INTEGER NOT NULL DEFAULT 0,
    last_visited_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS history_last_visited ON history(last_visited_at DESC);

CREATE TABLE IF NOT EXISTS bookmarks (
    id         INTEGER PRIMARY KEY,
    folder     TEXT    NOT NULL DEFAULT 'Bookmarks Bar',
    title      TEXT    NOT NULL,
    url        TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bookmarks_url ON bookmarks(url);

CREATE TABLE IF NOT EXISTS downloads (
    id             INTEGER PRIMARY KEY,
    filename       TEXT    NOT NULL,
    url            TEXT    NOT NULL,
    save_path      TEXT    NOT NULL,
    total_bytes    INTEGER NOT NULL DEFAULT 0,
    received_bytes INTEGER NOT NULL DEFAULT 0,
    state          TEXT    NOT NULL DEFAULT 'in_progress'
                   CHECK (state IN ('in_progress', 'completed', 'failed', 'canceled')),
    started_at     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS site_permissions (
    origin            TEXT PRIMARY KEY,
    notifications     INTEGER NOT NULL DEFAULT 0,
    autoplay          INTEGER NOT NULL DEFAULT 1,
    AllowMixedContent INTEGER NOT NULL DEFAULT 0
);
"#;

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEntry {
    pub id: i64,
    pub url: String,
    pub title: String,
    pub visit_count: i64,
    pub last_visited_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bookmark {
    pub id: i64,
    pub folder: String,
    pub title: String,
    pub url: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadState {
    InProgress,
    Completed,
    Failed,
    Canceled,
}

impl DownloadState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            "canceled" => Self::Canceled,
            _ => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadRecord {
    pub id: i64,
    pub filename: String,
    pub url: String,
    pub save_path: PathBuf,
    pub total_bytes: u64,
    pub received_bytes: u64,
    pub state: DownloadState,
    pub started_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SitePermissions {
    pub notifications: bool,
    pub autoplay: bool,
    pub allow_mixed_content: bool,
}

impl Default for SitePermissions {
    fn default() -> Self {
        Self { notifications: false, autoplay: true, allow_mixed_content: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Notifications,
    Autoplay,
    AllowMixedContent,
}

impl Permission {
    fn column(self) -> &'static str {
        match self {
            Self::Notifications => "notifications",
            Self::Autoplay => "autoplay",
            Self::AllowMixedContent => "AllowMixedContent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    History,
    Bookmark,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub kind: SuggestionKind,
    pub title: String,
    pub url: String,
}

pub struct Database {
    pub(super) conn: Connection,
}

impl Database {
    pub fn default_path() -> PathBuf {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from(".local/share"))
            .join("prism")
            .join("prism.db")
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA).context("cannot create schema")?;
        conn.execute_batch(super::extensions_db::SCHEMA).context("cannot create the extensions schema")?;
        conn.execute_batch(super::filters_db::SCHEMA).context("cannot create the filter-list schema")?;
        conn.execute_batch(super::topsites_db::SCHEMA).context("cannot create the New Tab shortcuts schema")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version < SCHEMA_VERSION {
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        // A crash leaves downloads "in progress" forever; they cannot resume.
        conn.execute("UPDATE downloads SET state = 'failed' WHERE state = 'in_progress'", [])?;
        Ok(Self { conn })
    }

    // ---------------- History ----------------

    pub fn record_visit(&self, url: &str, title: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO history (url, title, visit_count, last_visited_at) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(url) DO UPDATE SET
                visit_count = visit_count + 1,
                last_visited_at = excluded.last_visited_at,
                title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE history.title END",
            params![url, title, now()],
        )?;
        Ok(())
    }

    pub fn update_title(&self, url: &str, title: &str) -> Result<()> {
        if title.is_empty() {
            return Ok(());
        }
        self.conn.execute("UPDATE history SET title = ?2 WHERE url = ?1", params![url, title])?;
        Ok(())
    }

    pub fn list_history(&self, query: &str, limit: usize) -> Result<Vec<HistoryEntry>> {
        let pattern = like_pattern(query);
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, url, title, visit_count, last_visited_at FROM history
             WHERE ?1 = '%%' OR url LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\'
             ORDER BY last_visited_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pattern, limit as i64], |r| {
            Ok(HistoryEntry {
                id: r.get(0)?,
                url: r.get(1)?,
                title: r.get(2)?,
                visit_count: r.get(3)?,
                last_visited_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_history(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM history WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Delete history visited at or after `since` (unix seconds; 0 = everything).
    pub fn clear_history(&self, since: i64) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM history WHERE last_visited_at >= ?1", params![since])?)
    }

    // ---------------- Bookmarks ----------------

    pub fn add_bookmark(&self, title: &str, url: &str, folder: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO bookmarks (folder, title, url, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![folder, title, url, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn is_bookmarked(&self, url: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT 1 FROM bookmarks WHERE url = ?1 LIMIT 1", params![url], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// Star-button behaviour: add if missing, otherwise remove every bookmark for the URL.
    /// Returns the new bookmarked state.
    pub fn toggle_bookmark(&self, title: &str, url: &str) -> Result<bool> {
        if self.is_bookmarked(url)? {
            self.conn.execute("DELETE FROM bookmarks WHERE url = ?1", params![url])?;
            Ok(false)
        } else {
            let title = if title.trim().is_empty() { url } else { title };
            self.add_bookmark(title, url, BOOKMARKS_BAR)?;
            Ok(true)
        }
    }

    pub fn update_bookmark(&self, id: i64, title: &str, url: &str, folder: &str) -> Result<()> {
        let folder = if folder.trim().is_empty() { BOOKMARKS_BAR } else { folder.trim() };
        self.conn.execute(
            "UPDATE bookmarks SET title = ?2, url = ?3, folder = ?4 WHERE id = ?1",
            params![id, title, url, folder],
        )?;
        Ok(())
    }

    pub fn delete_bookmark(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn list_bookmarks(&self, query: &str) -> Result<Vec<Bookmark>> {
        let pattern = like_pattern(query);
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, folder, title, url, created_at FROM bookmarks
             WHERE ?1 = '%%' OR url LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\' OR folder LIKE ?1 ESCAPE '\\'
             ORDER BY folder COLLATE NOCASE, created_at",
        )?;
        let rows = stmt.query_map(params![pattern], row_to_bookmark)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn bookmarks_in_folder(&self, folder: &str) -> Result<Vec<Bookmark>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, folder, title, url, created_at FROM bookmarks WHERE folder = ?1 ORDER BY created_at",
        )?;
        let rows = stmt.query_map(params![folder], row_to_bookmark)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---------------- Omnibox ----------------

    /// Top history and bookmark matches for live address-bar autocomplete.
    /// Bookmarks rank first, then history by visit count with a bonus for
    /// host-prefix matches ("git" → `https://github.com/...`).
    pub fn search_omnibox(&self, query: &str, limit: usize) -> Result<Vec<Suggestion>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let contains = like_pattern(q);
        let escaped = escape_like(&q.to_lowercase());
        let prefix = format!("%://{escaped}%");
        let www_prefix = format!("%://www.{escaped}%");
        let mut stmt = self.conn.prepare_cached(
            "SELECT kind, url, title, score FROM (
                SELECT 2 AS kind, url, title,
                       10000 + (CASE WHEN lower(url) LIKE ?2 ESCAPE '\\' OR lower(url) LIKE ?3 ESCAPE '\\' THEN 5000 ELSE 0 END) AS score
                  FROM bookmarks
                 WHERE url LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\'
                UNION ALL
                SELECT 1 AS kind, url, title,
                       visit_count * 10
                       + (CASE WHEN lower(url) LIKE ?2 ESCAPE '\\' OR lower(url) LIKE ?3 ESCAPE '\\' THEN 5000 ELSE 0 END)
                       + (last_visited_at / 86400) AS score
                  FROM history
                 WHERE url LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\'
             ) ORDER BY kind DESC, score DESC LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![contains, prefix, www_prefix, (limit * 3) as i64], |r| {
            let kind: i64 = r.get(0)?;
            Ok(Suggestion {
                kind: if kind == 2 { SuggestionKind::Bookmark } else { SuggestionKind::History },
                url: r.get(1)?,
                title: r.get(2)?,
            })
        })?;
        let mut out: Vec<Suggestion> = Vec::with_capacity(limit);
        for s in rows {
            let s = s?;
            if !out.iter().any(|o| o.url == s.url) {
                out.push(s);
            }
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    // ---------------- Downloads ----------------

    pub fn insert_download(&self, filename: &str, url: &str, save_path: &Path, total: u64) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO downloads (filename, url, save_path, total_bytes, received_bytes, state, started_at)
             VALUES (?1, ?2, ?3, ?4, 0, 'in_progress', ?5)",
            params![filename, url, save_path.to_string_lossy(), total as i64, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_download(&self, id: i64, received: u64, total: u64, state: DownloadState) -> Result<()> {
        self.conn.execute(
            "UPDATE downloads SET received_bytes = ?2, total_bytes = ?3, state = ?4 WHERE id = ?1",
            params![id, received as i64, total as i64, state.as_str()],
        )?;
        Ok(())
    }

    pub fn list_downloads(&self, limit: usize) -> Result<Vec<DownloadRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, filename, url, save_path, total_bytes, received_bytes, state, started_at
             FROM downloads ORDER BY started_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            let path: String = r.get(3)?;
            let state: String = r.get(6)?;
            Ok(DownloadRecord {
                id: r.get(0)?,
                filename: r.get(1)?,
                url: r.get(2)?,
                save_path: PathBuf::from(path),
                total_bytes: r.get::<_, i64>(4)?.max(0) as u64,
                received_bytes: r.get::<_, i64>(5)?.max(0) as u64,
                state: DownloadState::parse(&state),
                started_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// "Clear List": forget every download that is not running. Files stay on disk.
    pub fn clear_finished_downloads(&self) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM downloads WHERE state <> 'in_progress'", [])?)
    }

    /// Forget one finished download (the file stays on disk). Running downloads are kept.
    pub fn delete_download(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM downloads WHERE id = ?1 AND state <> 'in_progress'", params![id])? > 0)
    }

    pub fn clear_downloads(&self, since: i64) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM downloads WHERE started_at >= ?1 AND state <> 'in_progress'", params![since])?)
    }

    // ---------------- Site permissions ----------------

    pub fn permissions(&self, origin: &str) -> Result<SitePermissions> {
        Ok(self
            .conn
            .query_row(
                "SELECT notifications, autoplay, AllowMixedContent FROM site_permissions WHERE origin = ?1",
                params![origin],
                |r| {
                    Ok(SitePermissions {
                        notifications: r.get::<_, i64>(0)? != 0,
                        autoplay: r.get::<_, i64>(1)? != 0,
                        allow_mixed_content: r.get::<_, i64>(2)? != 0,
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn set_permission(&self, origin: &str, permission: Permission, value: bool) -> Result<()> {
        let defaults = SitePermissions::default();
        self.conn.execute(
            "INSERT OR IGNORE INTO site_permissions (origin, notifications, autoplay, AllowMixedContent)
             VALUES (?1, ?2, ?3, ?4)",
            params![origin, defaults.notifications, defaults.autoplay, defaults.allow_mixed_content],
        )?;
        // Column names come from a fixed enum, never from user input.
        let sql = format!("UPDATE site_permissions SET {} = ?2 WHERE origin = ?1", permission.column());
        self.conn.execute(&sql, params![origin, value])?;
        Ok(())
    }

    pub fn clear_permissions(&self, origin: &str) -> Result<()> {
        self.conn.execute("DELETE FROM site_permissions WHERE origin = ?1", params![origin])?;
        Ok(())
    }
}

fn row_to_bookmark(r: &rusqlite::Row<'_>) -> rusqlite::Result<Bookmark> {
    Ok(Bookmark { id: r.get(0)?, folder: r.get(1)?, title: r.get(2)?, url: r.get(3)?, created_at: r.get(4)? })
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `%query%` with LIKE wildcards escaped; the empty query yields `%%` (match all).
fn like_pattern(query: &str) -> String {
    format!("%{}%", escape_like(query.trim()))
}

/// Short human timestamp ("just now", "5 min ago", "2024-05-01").
pub fn format_relative(ts: i64) -> String {
    let delta = now() - ts;
    match delta {
        d if d < 60 => "just now".into(),
        d if d < 3600 => format!("{} min ago", d / 60),
        d if d < 86_400 => format!("{} h ago", d / 3600),
        d if d < 7 * 86_400 => format!("{} days ago", d / 86_400),
        _ => {
            let (y, m, d) = civil_from_days(ts.div_euclid(86_400));
            format!("{y:04}-{m:02}-{d:02}")
        }
    }
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian (H. Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_upsert_and_search() {
        let db = Database::open_in_memory().unwrap();
        db.record_visit("https://github.com/rust-lang", "Rust").unwrap();
        db.record_visit("https://github.com/rust-lang", "").unwrap();
        db.record_visit("https://example.com/github-mirror", "Mirror").unwrap();
        let all = db.list_history("", 10).unwrap();
        assert_eq!(all.len(), 2);
        let gh = all.iter().find(|h| h.url.contains("rust-lang")).unwrap();
        assert_eq!(gh.visit_count, 2);
        assert_eq!(gh.title, "Rust", "empty titles never overwrite");

        let s = db.search_omnibox("git", 6).unwrap();
        assert_eq!(s[0].url, "https://github.com/rust-lang", "host-prefix match ranks first");
        assert_eq!(db.search_omnibox("   ", 6).unwrap(), vec![]);
        assert!(db.search_omnibox("100%", 6).unwrap().is_empty(), "wildcards are escaped");
    }

    #[test]
    fn bookmarks_toggle_and_rank() {
        let db = Database::open_in_memory().unwrap();
        db.record_visit("https://news.test/", "News").unwrap();
        assert!(db.toggle_bookmark("News", "https://news.test/").unwrap());
        assert!(db.is_bookmarked("https://news.test/").unwrap());
        let s = db.search_omnibox("news", 6).unwrap();
        assert_eq!(s.len(), 1, "duplicates collapse");
        assert_eq!(s[0].kind, SuggestionKind::Bookmark);
        let id = db.bookmarks_in_folder(BOOKMARKS_BAR).unwrap()[0].id;
        db.update_bookmark(id, "Daily", "https://news.test/", "").unwrap();
        assert_eq!(db.list_bookmarks("daily").unwrap()[0].folder, BOOKMARKS_BAR);
        assert!(!db.toggle_bookmark("", "https://news.test/").unwrap());
        assert!(db.list_bookmarks("").unwrap().is_empty());
    }

    #[test]
    fn downloads_and_permissions() {
        let db = Database::open_in_memory().unwrap();
        let id = db.insert_download("a.zip", "https://x/a.zip", Path::new("/tmp/a.zip"), 10).unwrap();
        db.update_download(id, 10, 10, DownloadState::Completed).unwrap();
        let list = db.list_downloads(10).unwrap();
        assert_eq!(list[0].state, DownloadState::Completed);
        let running = db.insert_download("b.zip", "https://x/b.zip", Path::new("/tmp/b.zip"), 10).unwrap();
        assert!(!db.delete_download(running).unwrap(), "a running download is never forgotten");
        assert!(db.delete_download(id).unwrap());
        assert!(!db.delete_download(id).unwrap());
        db.update_download(running, 3, 10, DownloadState::Canceled).unwrap();
        assert_eq!(db.clear_finished_downloads().unwrap(), 1);

        let o = "https://site.test";
        assert_eq!(db.permissions(o).unwrap(), SitePermissions::default());
        db.set_permission(o, Permission::Notifications, true).unwrap();
        db.set_permission(o, Permission::Autoplay, false).unwrap();
        let p = db.permissions(o).unwrap();
        assert!(p.notifications && !p.autoplay && !p.allow_mixed_content);
    }

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
    }
}
