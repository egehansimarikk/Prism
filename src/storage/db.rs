//! History, bookmarks and downloads of one profile. The other tables live in
//! `browser_db`, `extensions_db` and `topsites_db`.
//!
//! The connection sits behind one mutex (`services::db()`); every query here
//! is an indexed lookup or a short bounded scan.

use std::fs::{OpenOptions, Permissions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

pub const BOOKMARKS_BAR: &str = "Bookmarks Bar";

/// 8: bookmark order (`bookmarks.position`).
/// 7: WebHID grants (`browser_db`).
/// 6: tab icons (`favicons`, `favicon_db`).
/// 5: settings, session, site settings, credentials and Chromium extensions (`browser_db`).
/// 4: New Tab shortcuts (`newtab_pins`, `newtab_hidden`).
/// 2: userscripts and user styles (`extensions`, `extension_values`).
const SCHEMA_VERSION: i64 = 8;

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
    created_at INTEGER NOT NULL,
    -- Order within the folder; gaps are allowed.
    position   INTEGER NOT NULL DEFAULT 0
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

/// Let only the user read `path` and the files SQLite keeps beside it.
pub fn make_private(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        let Ok(found) = std::fs::metadata(&file) else { continue };
        if found.permissions().mode() & 0o077 != 0
            && let Err(err) = std::fs::set_permissions(&file, Permissions::from_mode(0o600))
        {
            eprintln!("prism: other users may be able to read {}: {err}", file.display());
        }
    }
}

/// Open a database that only the user can read, or create it.
pub(super) fn open_private(path: &Path) -> rusqlite::Result<Connection> {
    // SQLite would create it for everyone; what it puts beside it gets the same mode. An existing file
    // is not opened here: closing it would drop the locks this process has on it.
    if !path.exists() {
        let _ = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path);
    }
    make_private(path);
    Connection::open(path)
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn = open_private(path).with_context(|| format!("cannot open {}", path.display()))?;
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
        conn.execute_batch(super::browser_db::SCHEMA).context("cannot create the browser schema")?;
        conn.execute_batch(super::topsites_db::SCHEMA).context("cannot create the New Tab shortcuts schema")?;
        conn.execute_batch(super::favicon_db::SCHEMA).context("cannot create the favicon schema")?;
        add_bookmark_positions(&conn).context("cannot order the bookmarks")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version < SCHEMA_VERSION {
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        let db = Self { conn };
        db.fail_interrupted_downloads()?;
        Ok(db)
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
            "INSERT INTO bookmarks (folder, title, url, created_at, position)
             VALUES (?1, ?2, ?3, ?4, (SELECT COALESCE(MAX(position), -1) + 1 FROM bookmarks WHERE folder = ?1))",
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
            // A bookmark that changes folder goes to the end of the new one.
            "UPDATE bookmarks SET title = ?2, url = ?3, folder = ?4,
                position = CASE WHEN folder = ?4 THEN position
                    ELSE (SELECT COALESCE(MAX(position), -1) + 1 FROM bookmarks WHERE folder = ?4) END
             WHERE id = ?1",
            params![id, title, url, folder],
        )?;
        Ok(())
    }

    pub fn delete_bookmark(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Move a bookmark to `new_index` within its folder (past the end = last).
    /// An unknown id or a move onto itself changes nothing.
    pub fn reorder_bookmark(&self, id: i64, new_index: usize) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let mut ids = {
            let mut stmt = tx.prepare_cached(
                "SELECT id FROM bookmarks WHERE folder = (SELECT folder FROM bookmarks WHERE id = ?1) ORDER BY position, id",
            )?;
            stmt.query_map(params![id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?
        };
        let Some(from) = ids.iter().position(|&other| other == id) else { return Ok(()) };
        let to = new_index.min(ids.len() - 1);
        if from == to {
            return Ok(());
        }
        ids.remove(from);
        ids.insert(to, id);
        {
            let mut stmt = tx.prepare_cached("UPDATE bookmarks SET position = ?2 WHERE id = ?1")?;
            for (position, id) in ids.iter().enumerate() {
                stmt.execute(params![id, position as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_bookmarks(&self, query: &str) -> Result<Vec<Bookmark>> {
        let pattern = like_pattern(query);
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, folder, title, url, created_at FROM bookmarks
             WHERE ?1 = '%%' OR url LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\' OR folder LIKE ?1 ESCAPE '\\'
             ORDER BY folder COLLATE NOCASE, position, id",
        )?;
        let rows = stmt.query_map(params![pattern], row_to_bookmark)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn bookmarks_in_folder(&self, folder: &str) -> Result<Vec<Bookmark>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, folder, title, url, created_at FROM bookmarks WHERE folder = ?1 ORDER BY position, id",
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
        let rows = stmt.query_map(params![limit as i64], download_record)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn download(&self, id: i64) -> Result<Option<DownloadRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, filename, url, save_path, total_bytes, received_bytes, state, started_at
             FROM downloads WHERE id = ?1",
        )?;
        Ok(stmt.query_row(params![id], download_record).optional()?)
    }

    /// The file is where it belongs, possibly under another name than planned.
    pub fn finish_download(&self, id: i64, filename: &str, save_path: &Path, total: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE downloads SET filename = ?2, save_path = ?3, total_bytes = ?4, received_bytes = ?4, state = 'completed' WHERE id = ?1",
            params![id, filename, save_path.to_string_lossy(), total as i64],
        )?;
        Ok(())
    }

    /// Whether an unfinished download other than `except` writes to `save_path`.
    pub fn download_under_way(&self, save_path: &Path, except: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM downloads WHERE save_path = ?1 AND id <> ?2 AND state = 'in_progress')",
            params![save_path.to_string_lossy(), except],
            |r| r.get(0),
        )?)
    }

    /// At start: what was in progress stays so only if it can be resumed.
    fn fail_interrupted_downloads(&self) -> Result<()> {
        let mut stmt = self.conn.prepare("SELECT id, save_path FROM downloads WHERE state = 'in_progress'")?;
        let interrupted: Vec<(i64, String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        for (id, path) in interrupted {
            if !crate::downloads::segmented::meta_path(Path::new(&path)).exists() {
                self.conn.execute("UPDATE downloads SET state = 'failed' WHERE id = ?1", params![id])?;
            }
        }
        Ok(())
    }

    /// Forget one finished download (the file stays on disk). Running downloads are kept.
    pub fn delete_download(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM downloads WHERE id = ?1 AND state <> 'in_progress'", params![id])? > 0)
    }

    /// "Clear List": forget what is not running and started at or after `since`.
    /// Files stay on disk.
    pub fn clear_downloads(&self, since: i64) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM downloads WHERE started_at >= ?1 AND state <> 'in_progress'", params![since])?)
    }
}

fn download_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRecord> {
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
}

/// Schema 8: number the bookmarks of an older database in the order they were
/// shown in until now (oldest first).
fn add_bookmark_positions(conn: &Connection) -> rusqlite::Result<()> {
    let columns: i64 =
        conn.query_row("SELECT COUNT(*) FROM pragma_table_info('bookmarks') WHERE name = 'position'", [], |r| r.get(0))?;
    if columns > 0 {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "ALTER TABLE bookmarks ADD COLUMN position INTEGER NOT NULL DEFAULT 0;
         UPDATE bookmarks SET position = (
             SELECT COUNT(*) FROM bookmarks AS earlier
             WHERE earlier.folder = bookmarks.folder
               AND (earlier.created_at, earlier.id) < (bookmarks.created_at, bookmarks.id));",
    )?;
    tx.commit()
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

    fn bar(db: &Database) -> Vec<String> {
        db.bookmarks_in_folder(BOOKMARKS_BAR).unwrap().into_iter().map(|b| b.title).collect()
    }

    fn filled(db: &Database) -> Vec<i64> {
        ["a", "b", "c"].iter().map(|t| db.add_bookmark(t, &format!("https://{t}.test/"), BOOKMARKS_BAR).unwrap()).collect()
    }

    #[test]
    fn bookmarks_update_and_delete() {
        let db = Database::open_in_memory().unwrap();
        let ids = filled(&db);
        db.update_bookmark(ids[1], "B2", "https://b2.test/", BOOKMARKS_BAR).unwrap();
        assert_eq!(bar(&db), ["a", "B2", "c"], "an edit keeps the place");
        assert!(db.is_bookmarked("https://b2.test/").unwrap());
        db.delete_bookmark(ids[0]).unwrap();
        db.add_bookmark("d", "https://d.test/", BOOKMARKS_BAR).unwrap();
        assert_eq!(bar(&db), ["B2", "c", "d"], "new ones go last");
        db.add_bookmark("x", "https://x.test/", "Other").unwrap();
        db.update_bookmark(ids[1], "B2", "https://b2.test/", "Other").unwrap();
        let other: Vec<_> = db.bookmarks_in_folder("Other").unwrap().into_iter().map(|b| b.title).collect();
        assert_eq!(other, ["x", "B2"], "a moved one goes last in its new folder");
    }

    #[test]
    fn bookmarks_reorder() {
        let db = Database::open_in_memory().unwrap();
        let ids = filled(&db);
        db.reorder_bookmark(ids[0], 2).unwrap();
        assert_eq!(bar(&db), ["b", "c", "a"], "first to last");
        db.reorder_bookmark(ids[0], 0).unwrap();
        assert_eq!(bar(&db), ["a", "b", "c"], "last to first");
        db.reorder_bookmark(ids[1], 1).unwrap();
        db.reorder_bookmark(ids[2], 99).unwrap();
        db.reorder_bookmark(12345, 0).unwrap();
        assert_eq!(bar(&db), ["a", "b", "c"], "no-op moves");
        db.delete_bookmark(ids[1]).unwrap();
        db.reorder_bookmark(ids[2], 0).unwrap();
        assert_eq!(bar(&db), ["c", "a"], "gaps in the numbering do not matter");
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn only_the_user_can_read_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prism.db");
        let files = ["prism.db", "prism.db-wal", "prism.db-shm"].map(|name| dir.path().join(name));
        let db = Database::open(&path).unwrap();
        db.add_bookmark("a", "https://a.test/", BOOKMARKS_BAR).unwrap();
        assert_eq!(files.each_ref().map(|f| mode(f)), [0o600; 3], "new");
        // As older versions left it, also after a crash. The other connection keeps the files there.
        for file in &files {
            std::fs::set_permissions(file, Permissions::from_mode(0o644)).unwrap();
        }
        let again = Database::open(&path).unwrap();
        assert_eq!(files.each_ref().map(|f| mode(f)), [0o600; 3], "existing");
        assert_eq!(bar(&again), ["a"]);
        let copy = dir.path().join("copy.db");
        again.copy_to(&copy).unwrap();
        assert_eq!(mode(&copy), 0o600, "copy");
    }

    #[test]
    fn bookmark_order_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prism.db");
        {
            let db = Database::open(&path).unwrap();
            let ids = filled(&db);
            db.reorder_bookmark(ids[2], 0).unwrap();
        }
        assert_eq!(bar(&Database::open(&path).unwrap()), ["c", "a", "b"]);
    }

    #[test]
    fn old_bookmarks_keep_their_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prism.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE bookmarks (id INTEGER PRIMARY KEY, folder TEXT NOT NULL DEFAULT 'Bookmarks Bar',
                     title TEXT NOT NULL, url TEXT NOT NULL, created_at INTEGER NOT NULL);
                 INSERT INTO bookmarks (title, url, created_at) VALUES
                     ('late', 'https://l.test/', 30), ('early', 'https://e.test/', 10), ('tie', 'https://t.test/', 30);
                 PRAGMA user_version = 7;",
            )
            .unwrap();
        let db = Database::open(&path).unwrap();
        assert_eq!(bar(&db), ["early", "late", "tie"]);
        db.add_bookmark("new", "https://n.test/", BOOKMARKS_BAR).unwrap();
        assert_eq!(bar(&db), ["early", "late", "tie", "new"]);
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
    fn a_restart_keeps_only_resumable_downloads_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prism.db");
        let (kept, lost) = (dir.path().join("kept.bin"), dir.path().join("lost.bin"));
        std::fs::write(crate::downloads::segmented::meta_path(&kept), "{}").unwrap();
        let db = Database::open(&path).unwrap();
        let a = db.insert_download("kept.bin", "https://x/k", &kept, 10).unwrap();
        let b = db.insert_download("lost.bin", "https://x/l", &lost, 10).unwrap();
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(db.download(a).unwrap().unwrap().state, DownloadState::InProgress);
        assert_eq!(db.download(b).unwrap().unwrap().state, DownloadState::Failed);
        assert!(db.download_under_way(&kept, b).unwrap() && !db.download_under_way(&kept, a).unwrap());
    }

    #[test]
    fn downloads_are_kept_while_running() {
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
        assert_eq!(db.clear_downloads(0).unwrap(), 1);
    }

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
    }
}
