//! Tab icons of one profile: the 32x32 RGBA favicon of each origin, so tabs
//! show their icon at once after a restart.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::db::{Database, now};

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS favicons (
    origin     TEXT PRIMARY KEY,
    icon_url   TEXT    NOT NULL,
    rgba       BLOB    NOT NULL,
    fetched_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS favicons_icon_url ON favicons(icon_url);
"#;

/// A cached icon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Favicon {
    pub icon_url: String,
    pub rgba: Vec<u8>,
    pub fetched_at: i64,
}

impl Database {
    pub fn put_favicon(&self, origin: &str, icon_url: &str, rgba: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO favicons (origin, icon_url, rgba, fetched_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(origin) DO UPDATE SET
                icon_url = excluded.icon_url, rgba = excluded.rgba, fetched_at = excluded.fetched_at",
            params![origin, icon_url, rgba, now()],
        )?;
        Ok(())
    }

    pub fn favicon(&self, origin: &str) -> Result<Option<Favicon>> {
        Ok(self
            .conn
            .query_row("SELECT icon_url, rgba, fetched_at FROM favicons WHERE origin = ?1", params![origin], |r| {
                Ok(Favicon { icon_url: r.get(0)?, rgba: r.get(1)?, fetched_at: r.get(2)? })
            })
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favicon_round_trip() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.favicon("https://example.com").unwrap(), None);
        let rgba: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        db.put_favicon("https://example.com", "https://example.com/a.png", &rgba).unwrap();
        let got = db.favicon("https://example.com").unwrap().unwrap();
        assert_eq!((got.icon_url.as_str(), &got.rgba), ("https://example.com/a.png", &rgba));
        assert!(got.fetched_at > 0);
        assert_eq!(db.favicon("https://other.example").unwrap(), None);
    }

    #[test]
    fn newer_icon_replaces_the_old_one() {
        let db = Database::open_in_memory().unwrap();
        db.put_favicon("https://e.com", "https://e.com/a.png", &[1; 4096]).unwrap();
        db.put_favicon("https://e.com", "https://e.com/b.ico", &[2; 4096]).unwrap();
        let got = db.favicon("https://e.com").unwrap().unwrap();
        assert_eq!((got.icon_url.as_str(), got.rgba[0]), ("https://e.com/b.ico", 2));
    }
}
