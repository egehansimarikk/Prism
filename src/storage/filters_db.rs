//! Filter-list registry, the per-site "pause blocking" list, and the
//! unpacked Chromium extensions loaded into the compatibility container.
//! List texts live in `~/.local/share/prism/extensions/filters/<id>.txt`.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::db::{Database, now};

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS filter_lists (
    id                INTEGER PRIMARY KEY,
    kind              TEXT    NOT NULL CHECK (kind IN ('builtin', 'url', 'custom', 'file')),
    title             TEXT    NOT NULL,
    url               TEXT    NOT NULL DEFAULT '',
    enabled           INTEGER NOT NULL DEFAULT 1,
    last_updated      INTEGER NOT NULL DEFAULT 0,
    expires_secs      INTEGER NOT NULL DEFAULT 0,
    etag              TEXT    NOT NULL DEFAULT '',
    last_modified     TEXT    NOT NULL DEFAULT '',
    rule_count        INTEGER NOT NULL DEFAULT 0,
    unsupported_count INTEGER NOT NULL DEFAULT 0,
    error             TEXT    NOT NULL DEFAULT '',
    compiled_sha      TEXT    NOT NULL DEFAULT '',
    added_at          INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS filter_allowlist (
    host     TEXT PRIMARY KEY,
    added_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS container_extensions (
    id               INTEGER PRIMARY KEY,
    name             TEXT    NOT NULL,
    version          TEXT    NOT NULL DEFAULT '',
    manifest_version INTEGER NOT NULL DEFAULT 3,
    source_path      TEXT    NOT NULL DEFAULT '',
    dir_name         TEXT    NOT NULL UNIQUE,
    enabled          INTEGER NOT NULL DEFAULT 1,
    added_at         INTEGER NOT NULL
);
"#;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterListRecord {
    pub id: i64,
    /// `builtin`, `url` (a subscription), `custom` ("My filters") or `file` (imported).
    pub kind: String,
    pub title: String,
    pub url: String,
    pub enabled: bool,
    pub last_updated: i64,
    /// From the list's `! Expires:`; 0 = the configured interval.
    pub expires_secs: i64,
    pub etag: String,
    pub last_modified: String,
    pub rule_count: i64,
    pub unsupported_count: i64,
    pub error: String,
    /// SHA-256 of the text the cached bytecode was compiled from.
    pub compiled_sha: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerExtensionRecord {
    pub id: i64,
    pub name: String,
    pub version: String,
    pub manifest_version: i64,
    /// Where the user loaded it from (for display only; Prism runs its own copy).
    pub source_path: String,
    /// Folder under the container's extension directory.
    pub dir_name: String,
    pub enabled: bool,
}

const FILTER_COLUMNS: &str =
    "id, kind, title, url, enabled, last_updated, expires_secs, etag, last_modified, rule_count, unsupported_count, error, compiled_sha";

fn filter_row(r: &rusqlite::Row) -> rusqlite::Result<FilterListRecord> {
    Ok(FilterListRecord {
        id: r.get(0)?,
        kind: r.get(1)?,
        title: r.get(2)?,
        url: r.get(3)?,
        enabled: r.get(4)?,
        last_updated: r.get(5)?,
        expires_secs: r.get(6)?,
        etag: r.get(7)?,
        last_modified: r.get(8)?,
        rule_count: r.get(9)?,
        unsupported_count: r.get(10)?,
        error: r.get(11)?,
        compiled_sha: r.get(12)?,
    })
}

impl Database {
    // ---------------- Filter lists ----------------

    pub fn insert_filter_list(&self, kind: &str, title: &str, url: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO filter_lists (kind, title, url, enabled, added_at) VALUES (?1, ?2, ?3, 1, ?4)",
            params![kind, title, url, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_filter_lists(&self) -> Result<Vec<FilterListRecord>> {
        let mut stmt = self.conn.prepare(&format!("SELECT {FILTER_COLUMNS} FROM filter_lists ORDER BY id"))?;
        let rows = stmt.query_map([], filter_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn filter_list(&self, id: i64) -> Result<Option<FilterListRecord>> {
        Ok(self.conn.query_row(&format!("SELECT {FILTER_COLUMNS} FROM filter_lists WHERE id = ?1"), params![id], filter_row).optional()?)
    }

    /// Everything but the id, kind and URL.
    pub fn update_filter_list(&self, r: &FilterListRecord) -> Result<()> {
        self.conn.execute(
            "UPDATE filter_lists SET title = ?2, enabled = ?3, last_updated = ?4, expires_secs = ?5, etag = ?6, last_modified = ?7,
             rule_count = ?8, unsupported_count = ?9, error = ?10, compiled_sha = ?11 WHERE id = ?1",
            params![
                r.id,
                r.title,
                r.enabled,
                r.last_updated,
                r.expires_secs,
                r.etag,
                r.last_modified,
                r.rule_count,
                r.unsupported_count,
                r.error,
                r.compiled_sha
            ],
        )?;
        Ok(())
    }

    pub fn delete_filter_list(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM filter_lists WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ---------------- Paused sites ----------------

    pub fn filter_allowlist(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT host FROM filter_allowlist ORDER BY host")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_filter_allowed(&self, host: &str, allowed: bool) -> Result<()> {
        if allowed {
            self.conn.execute("INSERT OR IGNORE INTO filter_allowlist (host, added_at) VALUES (?1, ?2)", params![host, now()])?;
        } else {
            self.conn.execute("DELETE FROM filter_allowlist WHERE host = ?1", params![host])?;
        }
        Ok(())
    }

    // ---------------- Container extensions ----------------

    pub fn insert_container_extension(&self, r: &ContainerExtensionRecord) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO container_extensions (name, version, manifest_version, source_path, dir_name, enabled, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(dir_name) DO UPDATE SET name = excluded.name, version = excluded.version,
                 manifest_version = excluded.manifest_version, source_path = excluded.source_path",
            params![r.name, r.version, r.manifest_version, r.source_path, r.dir_name, r.enabled, now()],
        )?;
        Ok(self.conn.query_row("SELECT id FROM container_extensions WHERE dir_name = ?1", params![r.dir_name], |row| row.get(0))?)
    }

    pub fn list_container_extensions(&self) -> Result<Vec<ContainerExtensionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, version, manifest_version, source_path, dir_name, enabled FROM container_extensions ORDER BY added_at, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ContainerExtensionRecord {
                id: r.get(0)?,
                name: r.get(1)?,
                version: r.get(2)?,
                manifest_version: r.get(3)?,
                source_path: r.get(4)?,
                dir_name: r.get(5)?,
                enabled: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_container_extension_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.conn.execute("UPDATE container_extensions SET enabled = ?2 WHERE id = ?1", params![id, enabled])?;
        Ok(())
    }

    pub fn delete_container_extension(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM container_extensions WHERE id = ?1", params![id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_lists_allowlist_and_container() {
        let db = Database::open_in_memory().unwrap();
        let id = db.insert_filter_list("url", "EasyList", "https://easylist.to/easylist/easylist.txt").unwrap();
        let mut r = db.filter_list(id).unwrap().unwrap();
        assert!(r.enabled && r.rule_count == 0);
        r.rule_count = 42;
        r.etag = "\"abc\"".into();
        r.compiled_sha = "ff".into();
        db.update_filter_list(&r).unwrap();
        assert_eq!(db.list_filter_lists().unwrap(), vec![r]);
        db.delete_filter_list(id).unwrap();
        assert!(db.filter_list(id).unwrap().is_none());

        db.set_filter_allowed("b.test", true).unwrap();
        db.set_filter_allowed("a.test", true).unwrap();
        db.set_filter_allowed("a.test", true).unwrap();
        assert_eq!(db.filter_allowlist().unwrap(), vec!["a.test", "b.test"]);
        db.set_filter_allowed("a.test", false).unwrap();
        assert_eq!(db.filter_allowlist().unwrap(), vec!["b.test"]);

        let rec = ContainerExtensionRecord {
            name: "X".into(),
            version: "1".into(),
            manifest_version: 3,
            dir_name: "x-1".into(),
            enabled: true,
            ..Default::default()
        };
        let a = db.insert_container_extension(&rec).unwrap();
        let b = db.insert_container_extension(&ContainerExtensionRecord { version: "2".into(), ..rec.clone() }).unwrap();
        assert_eq!(a, b, "re-adding the same folder updates it");
        db.set_container_extension_enabled(a, false).unwrap();
        let list = db.list_container_extensions().unwrap();
        assert_eq!((list.len(), list[0].version.as_str(), list[0].enabled), (1, "2", false));
        db.delete_container_extension(a).unwrap();
        assert!(db.list_container_extensions().unwrap().is_empty());
    }
}
