//! Settings, session, per-site settings, saved logins and installed Chromium
//! extensions.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::db::{Database, now};

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS site_settings (
    host  TEXT NOT NULL,
    key   TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (host, key)
);
CREATE TABLE IF NOT EXISTS hid_permissions (
    origin     TEXT    NOT NULL,
    vendor_id  INTEGER NOT NULL,
    product_id INTEGER NOT NULL,
    name       TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    PRIMARY KEY (origin, vendor_id, product_id)
);
CREATE TABLE IF NOT EXISTS credentials (
    id         INTEGER PRIMARY KEY,
    origin     TEXT    NOT NULL,
    username   TEXT    NOT NULL,
    secret     BLOB    NOT NULL,
    created_at INTEGER NOT NULL,
    used_at    INTEGER NOT NULL DEFAULT 0,
    UNIQUE (origin, username)
);
CREATE TABLE IF NOT EXISTS chrome_extensions (
    id           TEXT PRIMARY KEY,
    name         TEXT    NOT NULL,
    version      TEXT    NOT NULL,
    description  TEXT    NOT NULL DEFAULT '',
    dir          TEXT    NOT NULL,
    source       TEXT    NOT NULL CHECK (source IN ('store', 'unpacked')),
    enabled      INTEGER NOT NULL DEFAULT 1,
    pinned       INTEGER NOT NULL DEFAULT 1,
    installed_at INTEGER NOT NULL
);
"#;

/// A device a site was allowed to use through WebHID.
#[derive(Debug, Clone, PartialEq)]
pub struct HidGrant {
    pub vendor_id: u16,
    pub product_id: u16,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CredentialRecord {
    pub id: i64,
    pub origin: String,
    pub username: String,
    /// Sealed by the vault.
    pub secret: Vec<u8>,
    pub created_at: i64,
    pub used_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChromeExtensionRecord {
    /// Chromium's 32-letter extension id.
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// The unpacked folder that is loaded.
    pub dir: String,
    /// `store` (auto-updated) or `unpacked` (developer mode).
    pub source: String,
    pub enabled: bool,
    /// Show its button in the toolbar.
    pub pinned: bool,
    pub installed_at: i64,
}

impl Database {
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0)).optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn remove_setting(&self, key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        Ok(())
    }

    // ---------------- Per-site settings ----------------

    pub fn site_settings(&self) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.conn.prepare_cached("SELECT host, key, value FROM site_settings")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `None` forgets the choice.
    pub fn set_site_setting(&self, host: &str, key: &str, value: Option<&str>) -> Result<()> {
        match value {
            Some(value) => self.conn.execute(
                "INSERT INTO site_settings (host, key, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT(host, key) DO UPDATE SET value = excluded.value",
                params![host, key, value],
            )?,
            None => self.conn.execute("DELETE FROM site_settings WHERE host = ?1 AND key = ?2", params![host, key])?,
        };
        Ok(())
    }

    // ---------------- WebHID ----------------

    pub fn grant_hid(&self, origin: &str, vendor_id: u16, product_id: u16, name: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO hid_permissions (origin, vendor_id, product_id, name, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(origin, vendor_id, product_id) DO UPDATE SET name = excluded.name",
            params![origin, vendor_id, product_id, name, now()],
        )?;
        Ok(())
    }

    pub fn hid_grants(&self, origin: &str) -> Result<Vec<HidGrant>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT vendor_id, product_id, name FROM hid_permissions WHERE origin = ?1 ORDER BY name, vendor_id, product_id",
        )?;
        let rows = stmt.query_map(params![origin], |r| Ok(HidGrant { vendor_id: r.get(0)?, product_id: r.get(1)?, name: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn revoke_hid(&self, origin: &str, vendor_id: u16, product_id: u16) -> Result<()> {
        self.conn.execute(
            "DELETE FROM hid_permissions WHERE origin = ?1 AND vendor_id = ?2 AND product_id = ?3",
            params![origin, vendor_id, product_id],
        )?;
        Ok(())
    }

    // ---------------- Saved logins ----------------

    pub fn credentials(&self, origin: Option<&str>) -> Result<Vec<CredentialRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, origin, username, secret, created_at, used_at FROM credentials
             WHERE ?1 IS NULL OR origin = ?1 ORDER BY used_at DESC, origin, username",
        )?;
        let rows = stmt.query_map(params![origin], |r| {
            Ok(CredentialRecord {
                id: r.get(0)?,
                origin: r.get(1)?,
                username: r.get(2)?,
                secret: r.get(3)?,
                created_at: r.get(4)?,
                used_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Insert or replace the login of `username` at `origin`.
    pub fn put_credential(&self, origin: &str, username: &str, secret: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO credentials (origin, username, secret, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(origin, username) DO UPDATE SET secret = excluded.secret",
            params![origin, username, secret, now()],
        )?;
        Ok(())
    }

    /// Change a login in place; false if it is gone. Fails if another one has this site and name.
    pub fn update_credential(&self, id: i64, origin: &str, username: &str, secret: &[u8]) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE credentials SET origin = ?2, username = ?3, secret = ?4 WHERE id = ?1",
            params![id, origin, username, secret],
        )?;
        Ok(changed > 0)
    }

    pub fn touch_credential(&self, id: i64) -> Result<()> {
        self.conn.execute("UPDATE credentials SET used_at = ?2 WHERE id = ?1", params![id, now()])?;
        Ok(())
    }

    pub fn delete_credential(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM credentials WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ---------------- Chromium extensions ----------------

    pub fn chrome_extensions(&self) -> Result<Vec<ChromeExtensionRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, name, version, description, dir, source, enabled, pinned, installed_at
             FROM chrome_extensions ORDER BY installed_at, name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ChromeExtensionRecord {
                id: r.get(0)?,
                name: r.get(1)?,
                version: r.get(2)?,
                description: r.get(3)?,
                dir: r.get(4)?,
                source: r.get(5)?,
                enabled: r.get(6)?,
                pinned: r.get(7)?,
                installed_at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Insert, or update everything but the user's enabled/pinned choices.
    pub fn put_chrome_extension(&self, r: &ChromeExtensionRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO chrome_extensions (id, name, version, description, dir, source, enabled, pinned, installed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, version = excluded.version,
                description = excluded.description, dir = excluded.dir, source = excluded.source",
            params![r.id, r.name, r.version, r.description, r.dir, r.source, r.enabled, r.pinned, r.installed_at],
        )?;
        Ok(())
    }

    pub fn set_chrome_extension_flags(&self, id: &str, enabled: bool, pinned: bool) -> Result<()> {
        self.conn.execute("UPDATE chrome_extensions SET enabled = ?2, pinned = ?3 WHERE id = ?1", params![id, enabled, pinned])?;
        Ok(())
    }

    pub fn delete_chrome_extension(&self, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM chrome_extensions WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ---------------- Import and backup ----------------

    /// Add a page from another browser's history; counts and dates are merged.
    pub fn import_visit(&self, url: &str, title: &str, visits: i64, last: i64) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO history (url, title, visit_count, last_visited_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(url) DO UPDATE SET
                    visit_count = MAX(visit_count, excluded.visit_count),
                    last_visited_at = MAX(last_visited_at, excluded.last_visited_at),
                    title = CASE WHEN history.title = '' THEN excluded.title ELSE history.title END",
            )?
            .execute(params![url, title, visits.max(1), last])?;
        Ok(())
    }

    /// Run `f` in one transaction (bulk imports).
    pub fn transaction<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(value) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(value)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    /// Write a consistent copy of the whole database to `path`.
    pub fn copy_to(&self, path: &std::path::Path) -> Result<()> {
        let mut copy = super::db::open_private(path)?;
        rusqlite::backup::Backup::new(&self.conn, &mut copy)?.run_to_completion(256, std::time::Duration::ZERO, None)?;
        Ok(())
    }

    /// Remove what must not leave this machine in a database copy.
    pub fn strip_secrets(&self) -> Result<()> {
        self.conn.execute_batch("DELETE FROM credentials; DELETE FROM settings WHERE key LIKE 'vault.%'; VACUUM;")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_and_site_settings() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.setting("a").unwrap(), None);
        db.set_setting("a", "1").unwrap();
        db.set_setting("a", "2").unwrap();
        assert_eq!(db.setting("a").unwrap().as_deref(), Some("2"));
        db.set_site_setting("x.test", "shield", Some("off")).unwrap();
        assert_eq!(db.site_settings().unwrap(), [("x.test".into(), "shield".into(), "off".into())]);
        db.set_site_setting("x.test", "shield", None).unwrap();
        assert!(db.site_settings().unwrap().is_empty());
    }

    #[test]
    fn logins_are_unique_per_site_and_user() {
        let db = Database::open_in_memory().unwrap();
        db.put_credential("https://a.test", "me", b"1").unwrap();
        db.put_credential("https://a.test", "me", b"2").unwrap();
        db.put_credential("https://b.test", "me", b"3").unwrap();
        let a = db.credentials(Some("https://a.test")).unwrap();
        assert_eq!((a.len(), a[0].secret.as_slice()), (1, b"2".as_slice()));
        assert_eq!(db.credentials(None).unwrap().len(), 2);
        db.strip_secrets().unwrap();
        assert!(db.credentials(None).unwrap().is_empty());
    }

    #[test]
    fn extension_updates_keep_the_users_choices() {
        let db = Database::open_in_memory().unwrap();
        let mut r = ChromeExtensionRecord {
            id: "a".repeat(32), name: "E".into(), version: "1".into(), description: String::new(), dir: "/e/1".into(),
            source: "store".into(), enabled: true, pinned: true, installed_at: 5,
        };
        db.put_chrome_extension(&r).unwrap();
        db.set_chrome_extension_flags(&r.id, false, false).unwrap();
        r.version = "2".into();
        db.put_chrome_extension(&r).unwrap();
        let got = &db.chrome_extensions().unwrap()[0];
        assert_eq!((got.version.as_str(), got.enabled, got.pinned), ("2", false, false));
    }

    #[test]
    fn imports_merge_and_roll_back() {
        let db = Database::open_in_memory().unwrap();
        db.record_visit("https://a.test/", "Mine").unwrap();
        db.import_visit("https://a.test/", "Theirs", 9, 1).unwrap();
        let h = &db.list_history("", 10).unwrap()[0];
        assert_eq!((h.title.as_str(), h.visit_count), ("Mine", 9));
        let failed: Result<()> = db.transaction(|db| {
            db.import_visit("https://b.test/", "", 1, 1)?;
            anyhow::bail!("stop")
        });
        assert!(failed.is_err());
        assert_eq!(db.list_history("", 10).unwrap().len(), 1);
    }

    #[test]
    fn webhid_grants_are_kept_per_origin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prism.db");
        let db = Database::open(&path).unwrap();
        db.grant_hid("https://hub.atk.pro", 0x373B, 0x1085, "Dongle").unwrap();
        db.grant_hid("https://hub.atk.pro", 0x373B, 0x1085, "Dongle 8K").unwrap();
        drop(db);
        let db = Database::open(&path).unwrap();
        let grants = db.hid_grants("https://hub.atk.pro").unwrap();
        assert_eq!(grants, [HidGrant { vendor_id: 0x373B, product_id: 0x1085, name: "Dongle 8K".into() }]);
        assert!(db.hid_grants("https://evil.test").unwrap().is_empty());
        db.revoke_hid("https://hub.atk.pro", 0x373B, 0x1085).unwrap();
        assert!(db.hid_grants("https://hub.atk.pro").unwrap().is_empty());
    }
}
