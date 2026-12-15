//! New Tab shortcuts: pinned tiles (`newtab_pins`, one row per grid slot) and
//! hosts the user removed from the frequently-visited fill (`newtab_hidden`).
//! The frequent sites themselves come from `history`.

use anyhow::Result;
use rusqlite::params;

use super::db::{Database, now};

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS newtab_pins (
    slot  INTEGER PRIMARY KEY CHECK (slot BETWEEN 0 AND 15),
    url   TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS newtab_hidden (
    host      TEXT PRIMARY KEY,
    hidden_at INTEGER NOT NULL
);
"#;

/// Number of grid slots a pin can occupy (two rows of eight).
pub const MAX_SLOTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub slot: usize,
    pub url: String,
    pub title: String,
}

/// A visited page, as a candidate for the frequent-sites fill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrequentSite {
    pub url: String,
    pub title: String,
}

/// Lower-case host of an http(s) URL, without a leading `www.`.
pub fn site_host(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let host = u.host_str()?.to_ascii_lowercase();
    Some(host.strip_prefix("www.").map(str::to_string).unwrap_or(host))
}

impl Database {
    pub fn pins(&self) -> Result<Vec<Pin>> {
        let mut stmt = self.conn.prepare_cached("SELECT slot, url, title FROM newtab_pins ORDER BY slot")?;
        let rows = stmt.query_map([], |r| Ok(Pin { slot: r.get::<_, i64>(0)? as usize, url: r.get(1)?, title: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Pin `url` to `slot` (replacing what was there). A URL is pinned once:
    /// pinning it elsewhere moves it. The host is shown again if it was hidden.
    pub fn set_pin(&self, slot: usize, url: &str, title: &str) -> Result<()> {
        anyhow::ensure!(slot < MAX_SLOTS, "slot {slot} is out of range");
        self.conn.execute("DELETE FROM newtab_pins WHERE url = ?1 AND slot <> ?2", params![url, slot as i64])?;
        self.conn.execute(
            "INSERT INTO newtab_pins (slot, url, title) VALUES (?1, ?2, ?3)
             ON CONFLICT(slot) DO UPDATE SET url = excluded.url, title = excluded.title",
            params![slot as i64, url, title],
        )?;
        if let Some(host) = site_host(url) {
            self.unhide_host(&host)?;
        }
        Ok(())
    }

    pub fn unpin(&self, slot: usize) -> Result<()> {
        self.conn.execute("DELETE FROM newtab_pins WHERE slot = ?1", params![slot as i64])?;
        Ok(())
    }

    pub fn hide_host(&self, host: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO newtab_hidden (host, hidden_at) VALUES (?1, ?2) ON CONFLICT(host) DO NOTHING",
            params![host, now()],
        )?;
        Ok(())
    }

    pub fn unhide_host(&self, host: &str) -> Result<()> {
        self.conn.execute("DELETE FROM newtab_hidden WHERE host = ?1", params![host])?;
        Ok(())
    }

    pub fn hidden_hosts(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT host FROM newtab_hidden")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The most visited http(s) pages, most visited first.
    pub fn frequent_history(&self, limit: usize) -> Result<Vec<FrequentSite>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT url, title FROM history
             WHERE url LIKE 'http://%' OR url LIKE 'https://%'
             ORDER BY visit_count DESC, last_visited_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| Ok(FrequentSite { url: r.get(0)?, title: r.get(1)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_normalised() {
        assert_eq!(site_host("https://www.Example.com/a?b").as_deref(), Some("example.com"));
        assert_eq!(site_host("http://localhost:8080/").as_deref(), Some("localhost"));
        assert_eq!(site_host("file:///etc/passwd"), None);
        assert_eq!(site_host("about:blank"), None);
        assert_eq!(site_host("nonsense"), None);
    }

    #[test]
    fn pins_upsert_move_and_unpin() {
        let db = Database::open_in_memory().unwrap();
        db.set_pin(0, "https://a.test/", "A").unwrap();
        db.set_pin(3, "https://b.test/", "B").unwrap();
        db.set_pin(0, "https://c.test/", "C").unwrap();
        let pins = db.pins().unwrap();
        assert_eq!(pins.iter().map(|p| (p.slot, p.title.as_str())).collect::<Vec<_>>(), [(0, "C"), (3, "B")]);

        // The same URL moves instead of duplicating.
        db.set_pin(5, "https://b.test/", "B2").unwrap();
        let pins = db.pins().unwrap();
        assert_eq!(pins.iter().map(|p| p.slot).collect::<Vec<_>>(), [0, 5]);
        assert_eq!(pins[1].title, "B2");

        db.unpin(0).unwrap();
        assert_eq!(db.pins().unwrap().iter().map(|p| p.slot).collect::<Vec<_>>(), [5]);
        assert!(db.set_pin(16, "https://x.test/", "").is_err());
    }

    #[test]
    fn hiding_and_pinning_interact() {
        let db = Database::open_in_memory().unwrap();
        db.hide_host("a.test").unwrap();
        db.hide_host("a.test").unwrap();
        assert_eq!(db.hidden_hosts().unwrap(), ["a.test"]);
        db.set_pin(0, "https://www.a.test/page", "A").unwrap();
        assert!(db.hidden_hosts().unwrap().is_empty(), "pinning shows the host again");
    }

    #[test]
    fn frequent_history_ranks_by_visits_and_skips_non_web() {
        let db = Database::open_in_memory().unwrap();
        for _ in 0..3 {
            db.record_visit("https://often.test/", "Often").unwrap();
        }
        db.record_visit("https://once.test/", "Once").unwrap();
        db.record_visit("file:///tmp/x.html", "Local").unwrap();
        let sites = db.frequent_history(10).unwrap();
        assert_eq!(sites.iter().map(|s| s.url.as_str()).collect::<Vec<_>>(), ["https://often.test/", "https://once.test/"]);
        assert_eq!(db.frequent_history(1).unwrap().len(), 1);
        // Clearing history leaves pins alone.
        db.set_pin(0, "https://pinned.test/", "P").unwrap();
        db.clear_history(0).unwrap();
        assert_eq!(db.pins().unwrap().len(), 1);
        assert!(db.frequent_history(10).unwrap().is_empty());
    }
}
