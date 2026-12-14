//! Userscript and user-style registry and per-script storage (`GM_setValue`)
//! in `prism.db`. The sources themselves live in
//! `~/.local/share/prism/extensions/` (see `browser::extensions::store`).

use rusqlite::params;

use super::db::{Database, now};
use anyhow::Result;

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS extensions (
    id            INTEGER PRIMARY KEY,
    kind          TEXT    NOT NULL CHECK (kind IN ('script', 'style')),
    uuid          TEXT    NOT NULL UNIQUE,
    name          TEXT    NOT NULL,
    namespace     TEXT    NOT NULL DEFAULT '',
    version       TEXT    NOT NULL DEFAULT '',
    description   TEXT    NOT NULL DEFAULT '',
    enabled       INTEGER NOT NULL DEFAULT 1,
    position      INTEGER NOT NULL DEFAULT 0,
    source_url    TEXT    NOT NULL DEFAULT '',
    meta_json     TEXT    NOT NULL DEFAULT '{}',
    settings_json TEXT    NOT NULL DEFAULT '{}',
    assets_json   TEXT    NOT NULL DEFAULT '{}',
    installed_at  INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS extension_values (
    ext_id     INTEGER NOT NULL REFERENCES extensions(id) ON DELETE CASCADE,
    key        TEXT    NOT NULL,
    value_json TEXT    NOT NULL,
    PRIMARY KEY (ext_id, key)
);
"#;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExtensionRecord {
    pub id: i64,
    pub kind: String,
    pub uuid: String,
    pub name: String,
    pub namespace: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub position: i64,
    pub source_url: String,
    pub meta_json: String,
    pub settings_json: String,
    pub assets_json: String,
    pub installed_at: i64,
    pub updated_at: i64,
}

impl Database {
    /// Insert a new item at the end of the injection order. Returns its id.
    pub fn insert_extension(&self, r: &ExtensionRecord) -> Result<i64> {
        let ts = now();
        self.conn.execute(
            "INSERT INTO extensions (kind, uuid, name, namespace, version, description, enabled, position, source_url,
                                     meta_json, settings_json, assets_json, installed_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, (SELECT COALESCE(MAX(position), 0) + 1 FROM extensions), ?8, ?9, ?10, ?11, ?12, ?12)",
            params![
                r.kind,
                r.uuid,
                r.name,
                r.namespace,
                r.version,
                r.description,
                r.enabled,
                r.source_url,
                r.meta_json,
                r.settings_json,
                r.assets_json,
                ts
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Replace an item's content after an update or an edit (settings, values and enabled state stay).
    pub fn update_extension_content(&self, r: &ExtensionRecord) -> Result<()> {
        self.conn.execute(
            "UPDATE extensions SET name = ?2, namespace = ?3, version = ?4, description = ?5, source_url = ?6,
                                   meta_json = ?7, assets_json = ?8, updated_at = ?9 WHERE id = ?1",
            params![r.id, r.name, r.namespace, r.version, r.description, r.source_url, r.meta_json, r.assets_json, now()],
        )?;
        Ok(())
    }

    pub fn set_extension_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.conn.execute("UPDATE extensions SET enabled = ?2 WHERE id = ?1", params![id, enabled])?;
        Ok(())
    }

    pub fn set_extension_settings(&self, id: i64, settings_json: &str) -> Result<()> {
        self.conn.execute("UPDATE extensions SET settings_json = ?2 WHERE id = ?1", params![id, settings_json])?;
        Ok(())
    }

    /// Delete an item and (by cascade) its stored values.
    pub fn delete_extension(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM extensions WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn list_extensions(&self) -> Result<Vec<ExtensionRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, kind, uuid, name, namespace, version, description, enabled, position, source_url,
                    meta_json, settings_json, assets_json, installed_at, updated_at
             FROM extensions ORDER BY position, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ExtensionRecord {
                id: r.get(0)?,
                kind: r.get(1)?,
                uuid: r.get(2)?,
                name: r.get(3)?,
                namespace: r.get(4)?,
                version: r.get(5)?,
                description: r.get(6)?,
                enabled: r.get::<_, i64>(7)? != 0,
                position: r.get(8)?,
                source_url: r.get(9)?,
                meta_json: r.get(10)?,
                settings_json: r.get(11)?,
                assets_json: r.get(12)?,
                installed_at: r.get(13)?,
                updated_at: r.get(14)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---------------- GM storage ----------------

    /// Every stored `(key, JSON value)` of one script.
    pub fn extension_values(&self, id: i64) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached("SELECT key, value_json FROM extension_values WHERE ext_id = ?1 ORDER BY key")?;
        let rows = stmt.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Bytes used by one script's storage (keys + JSON values).
    pub fn extension_storage_bytes(&self, id: i64) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(length(CAST(key AS BLOB)) + length(CAST(value_json AS BLOB))), 0) FROM extension_values WHERE ext_id = ?1",
            params![id],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// Apply a batch of `GM_setValue` / `GM_deleteValue` atomically.
    pub fn apply_extension_storage(&self, id: i64, set: &[(String, String)], delete: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut put = tx.prepare_cached(
                "INSERT INTO extension_values (ext_id, key, value_json) VALUES (?1, ?2, ?3)
                 ON CONFLICT(ext_id, key) DO UPDATE SET value_json = excluded.value_json",
            )?;
            for (key, value) in set {
                put.execute(params![id, key, value])?;
            }
            let mut del = tx.prepare_cached("DELETE FROM extension_values WHERE ext_id = ?1 AND key = ?2")?;
            for key in delete {
                del.execute(params![id, key])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_extension_values(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM extension_values WHERE ext_id = ?1", params![id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str) -> ExtensionRecord {
        ExtensionRecord {
            kind: "script".into(),
            uuid: format!("uuid-{name}"),
            name: name.into(),
            namespace: "ns".into(),
            enabled: true,
            meta_json: "{}".into(),
            settings_json: "{}".into(),
            assets_json: "{}".into(),
            ..ExtensionRecord::default()
        }
    }

    #[test]
    fn registry_and_storage() {
        let db = Database::open_in_memory().unwrap();
        let a = db.insert_extension(&record("a")).unwrap();
        let b = db.insert_extension(&record("b")).unwrap();
        let list = db.list_extensions().unwrap();
        assert_eq!(list.iter().map(|r| r.id).collect::<Vec<_>>(), vec![a, b], "injection order is install order");
        assert!(list[1].position > list[0].position);

        db.set_extension_enabled(a, false).unwrap();
        db.set_extension_settings(a, r#"{"user_matches":["x.test"]}"#).unwrap();
        let mut updated = db.list_extensions().unwrap().remove(0);
        assert!(!updated.enabled);
        updated.version = "2.0".into();
        db.update_extension_content(&updated).unwrap();
        let again = db.list_extensions().unwrap().remove(0);
        assert_eq!((again.version.as_str(), again.settings_json.as_str()), ("2.0", r#"{"user_matches":["x.test"]}"#));

        db.apply_extension_storage(a, &[("k".into(), "1".into()), ("j".into(), "\"v\"".into())], &[]).unwrap();
        db.apply_extension_storage(a, &[("k".into(), "2".into())], &["j".into()]).unwrap();
        assert_eq!(db.extension_values(a).unwrap(), vec![("k".to_string(), "2".to_string())]);
        assert_eq!(db.extension_storage_bytes(a).unwrap(), 2);
        db.apply_extension_storage(b, &[("z".into(), "0".into())], &[]).unwrap();

        db.delete_extension(a).unwrap();
        assert!(db.extension_values(a).unwrap().is_empty(), "values are deleted with their script");
        assert_eq!(db.extension_values(b).unwrap().len(), 1, "other scripts keep theirs");
        db.clear_extension_values(b).unwrap();
        assert!(db.extension_values(b).unwrap().is_empty());
    }
}
