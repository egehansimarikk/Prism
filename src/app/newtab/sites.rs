//! The New Tab shortcut tiles: pinned sites plus the most visited ones,
//! their icons, and the Add / Pin / Edit / Remove actions.

use std::time::Duration;

use serde::Serialize;

use super::super::{App, post};
use crate::browser::engine::normalize_input;
use crate::storage::topsites_db::{FrequentSite, Pin, site_host};
use crate::system::favicons;

/// Tiles per row on the page.
const COLUMNS: usize = 8;
/// Visited pages considered for the fill (one tile per host).
const FREQUENT_CANDIDATES: usize = 200;

/// One shortcut tile, as the page receives it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Tile {
    pub url: String,
    pub label: String,
    pub host: String,
    pub pinned: bool,
    /// The site's icon as a `data:` URL, once cached.
    pub icon: Option<String>,
}

/// `scheme://host[:port]/` of an http(s) URL.
fn origin_url(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| format!("{}/", u.origin().ascii_serialization()))
}

/// The host to fetch an icon from (the tile's own host, `www.` included).
fn icon_host(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.host_str().map(str::to_ascii_lowercase)).flatten()
}

/// Lay out `slots` tiles. Pins keep their slot (those beyond `slots` stay
/// stored but are not shown); the frequent sites fill the remaining slots in
/// order, one per host, skipping hidden hosts and hosts that are pinned.
pub(super) fn compose_top_sites(pins: &[Pin], frequent: &[FrequentSite], hidden: &[String], slots: usize) -> Vec<Option<Tile>> {
    let mut out: Vec<Option<Tile>> = (0..slots).map(|_| None).collect();
    let mut seen: Vec<String> = hidden.to_vec();
    for pin in pins.iter().filter(|p| p.slot < slots) {
        let host = site_host(&pin.url).unwrap_or_default();
        let title = pin.title.trim();
        out[pin.slot] = Some(Tile {
            url: pin.url.clone(),
            label: if title.is_empty() { host.clone() } else { title.to_string() },
            host: host.clone(),
            pinned: true,
            icon: None,
        });
        seen.push(host);
    }
    let mut free = (0..slots).filter(|&i| out[i].is_none()).collect::<Vec<_>>().into_iter();
    for site in frequent {
        let Some(host) = site_host(&site.url) else { continue };
        if seen.contains(&host) {
            continue;
        }
        let (Some(slot), Some(url)) = (free.next(), origin_url(&site.url)) else { break };
        seen.push(host.clone());
        out[slot] = Some(Tile { url, label: host.clone(), host, pinned: false, icon: None });
    }
    out
}

/// A shortcut address typed by the user, as an http(s) URL. Plain words are
/// refused instead of turning into a search.
pub(super) fn shortcut_url(input: &str, search_template: &str) -> Option<String> {
    let text = input.trim();
    let looks_like_address = text.contains("://") || text.contains('.') || text.contains(':') || text.starts_with("localhost");
    if text.is_empty() || text.chars().any(char::is_whitespace) || !looks_like_address {
        return None;
    }
    // `scheme:rest`: only http(s) URLs, or `host:port`. Anything else
    // (`javascript:`, `data:`, `mailto:`, `ftp://`) would end up as a search.
    if let Some((scheme, rest)) = text.split_once(':') {
        let explicit = rest.starts_with("//");
        let port = rest.chars().next().is_some_and(|c| c.is_ascii_digit());
        let web = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
        if !(explicit && web || port && !explicit) {
            return None;
        }
    }
    let url = url::Url::parse(&normalize_input(text, search_template, false)).ok()?;
    site_host(url.as_str()).map(|_| url.to_string())
}

impl App {
    fn slot_count(&self) -> usize {
        self.config.borrow().appearance.newtab_shortcut_rows.clamp(1, 2) as usize * COLUMNS
    }

    /// The current layout, without icons.
    fn compose_tiles(&self) -> Vec<Option<Tile>> {
        let pins = self.db.pins().unwrap_or_default();
        let frequent = self.db.frequent_history(FREQUENT_CANDIDATES).unwrap_or_default();
        let hidden = self.db.hidden_hosts().unwrap_or_default();
        compose_top_sites(&pins, &frequent, &hidden, self.slot_count())
    }

    /// Rebuild the tiles and push them to the engine (and open New Tab
    /// pages), queueing a fetch for every icon not cached yet.
    pub(in crate::app) fn refresh_newtab_sites(&self) {
        let dir = favicons::cache_dir();
        let mut tiles = self.compose_tiles();
        let mut wanted = Vec::new();
        for tile in tiles.iter_mut().flatten() {
            if let Some(host) = icon_host(&tile.url) {
                tile.icon = self.icon_for(&dir, &host, &mut wanted);
            }
        }
        let template = self.config.borrow().general.search_engine_url.replace("%s", "x");
        let engine_icon = icon_host(&template).and_then(|host| self.icon_for(&dir, &host, &mut wanted));
        let json = serde_json::json!({ "tiles": tiles, "engine_icon": engine_icon });
        self.engine.borrow_mut().set_newtab_sites(json.to_string().into());
        for host in wanted {
            self.fetch_favicon(host);
        }
    }

    /// The cached icon of `host`; queues `host` in `wanted` when it should be fetched.
    fn icon_for(&self, dir: &std::path::Path, host: &str, wanted: &mut Vec<String>) -> Option<String> {
        if let Some(icon) = self.icon_memo.borrow().get(host) {
            return Some(icon.clone());
        }
        if let Some(icon) = favicons::cached(dir, host) {
            self.icon_memo.borrow_mut().insert(host.to_string(), icon.clone());
            return Some(icon);
        }
        if favicons::needs_fetch(dir, host) && !wanted.iter().any(|h| h == host) {
            wanted.push(host.to_string());
        }
        None
    }

    fn fetch_favicon(&self, host: String) {
        if !self.favicon_inflight.borrow_mut().insert(host.clone()) {
            return;
        }
        let permits = self.favicon_permits.clone();
        self.rt.spawn(async move {
            let dir = favicons::cache_dir();
            let ok = match permits.acquire().await {
                Ok(_permit) => tokio::time::timeout(Duration::from_secs(30), favicons::fetch(&dir, &host)).await.is_ok_and(|r| r.is_ok()),
                Err(_) => false,
            };
            post(move |app, _| {
                app.favicon_inflight.borrow_mut().remove(&host);
                if ok {
                    app.refresh_newtab_sites();
                }
            });
        });
    }

    fn shortcut_error(&self) {
        self.banner("Enter a web address, like example.com.", true, Some(5));
    }

    pub(super) fn add_shortcut(&self, input: &str, title: &str) {
        let template = self.config.borrow().general.search_engine_url.clone();
        let Some(url) = shortcut_url(input, &template) else { return self.shortcut_error() };
        let Some(slot) = self.compose_tiles().iter().position(Option::is_none) else {
            let hint = if self.slot_count() == COLUMNS { "Remove one, or show two rows." } else { "Remove one first." };
            return self.banner(&format!("There is no room for another shortcut. {hint}"), true, Some(6));
        };
        self.store_pin(slot, &url, title);
    }

    pub(super) fn pin_shortcut(&self, slot: usize, input: &str, title: &str) {
        let template = self.config.borrow().general.search_engine_url.clone();
        match shortcut_url(input, &template) {
            Some(url) => self.store_pin(slot, &url, title),
            None => self.shortcut_error(),
        }
    }

    fn store_pin(&self, slot: usize, url: &str, title: &str) {
        if let Err(err) = self.db.set_pin(slot, url, title) {
            self.banner(&format!("Could not save the shortcut: {err:#}"), true, Some(6));
        }
        self.refresh_newtab_sites();
    }

    pub(super) fn unpin_shortcut(&self, slot: usize) {
        let _ = self.db.unpin(slot);
        self.refresh_newtab_sites();
    }

    /// Remove a tile: drop its pin (only if the slot still holds that URL, in
    /// case the page is out of date) and stop suggesting its site.
    pub(super) fn remove_shortcut(&self, slot: usize, url: &str) {
        let pinned_here = self.db.pins().unwrap_or_default().iter().any(|p| p.slot == slot && p.url == url);
        if pinned_here {
            let _ = self.db.unpin(slot);
        }
        if let Some(host) = site_host(url) {
            let _ = self.db.hide_host(&host);
        }
        self.refresh_newtab_sites();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(slot: usize, url: &str, title: &str) -> Pin {
        Pin { slot, url: url.into(), title: title.into() }
    }
    fn freq(url: &str) -> FrequentSite {
        FrequentSite { url: url.into(), title: String::new() }
    }
    fn urls(tiles: &[Option<Tile>]) -> Vec<Option<&str>> {
        tiles.iter().map(|t| t.as_ref().map(|t| t.url.as_str())).collect()
    }

    #[test]
    fn pins_keep_their_slot_and_frequent_sites_fill_the_rest() {
        let tiles = compose_top_sites(
            &[pin(1, "https://pinned.test/x", "Mine"), pin(3, "https://other.test/", "")],
            &[freq("https://a.test/deep/page?q=1"), freq("https://b.test/"), freq("https://c.test/"), freq("https://d.test/")],
            &[],
            8,
        );
        assert_eq!(
            urls(&tiles),
            [
                Some("https://a.test/"),
                Some("https://pinned.test/x"),
                Some("https://b.test/"),
                Some("https://other.test/"),
                Some("https://c.test/"),
                Some("https://d.test/"),
                None,
                None
            ]
        );
        let pinned = tiles[1].as_ref().unwrap();
        assert!(pinned.pinned && pinned.label == "Mine" && pinned.host == "pinned.test");
        assert_eq!(tiles[3].as_ref().unwrap().label, "other.test", "an untitled pin shows its host");
        let freq0 = tiles[0].as_ref().unwrap();
        assert!(!freq0.pinned && freq0.label == "a.test", "frequent tiles link to the site's home page");
    }

    #[test]
    fn hosts_appear_once_and_hidden_or_pinned_hosts_are_skipped() {
        let tiles = compose_top_sites(
            &[pin(0, "https://www.pinned.test/", "P")],
            &[
                freq("https://pinned.test/other"),
                freq("https://hidden.test/"),
                freq("https://www.dup.test/a"),
                freq("https://dup.test/b"),
                freq("file:///tmp/x"),
                freq("https://ok.test:8443/"),
            ],
            &["hidden.test".into()],
            8,
        );
        assert_eq!(urls(&tiles)[..3], [Some("https://www.pinned.test/"), Some("https://www.dup.test/"), Some("https://ok.test:8443/")]);
        assert!(tiles[3..].iter().all(Option::is_none));
    }

    #[test]
    fn row_count_limits_slots_but_keeps_hidden_pins() {
        let pins = [pin(2, "https://a.test/", "A"), pin(9, "https://far.test/", "Far")];
        let one = compose_top_sites(&pins, &[], &[], 8);
        assert_eq!(one.len(), 8);
        assert!(urls(&one).contains(&Some("https://a.test/")) && !urls(&one).contains(&Some("https://far.test/")));
        let two = compose_top_sites(&pins, &[], &[], 16);
        assert_eq!(two.len(), 16);
        assert_eq!(two[9].as_ref().unwrap().label, "Far");
        // A full grid has no open slot (so no Add tile).
        let many: Vec<_> = (0..20).map(|i| freq(&format!("https://s{i}.test/"))).collect();
        assert!(compose_top_sites(&[], &many, &[], 8).iter().all(Option::is_some));
    }

    #[test]
    fn shortcut_addresses_are_validated() {
        let t = "https://duck.test/?q=%s";
        assert_eq!(shortcut_url("github.com", t).as_deref(), Some("https://github.com/"));
        assert_eq!(shortcut_url("  http://localhost:3000/app ", t).as_deref(), Some("http://localhost:3000/app"));
        assert_eq!(shortcut_url("localhost:8080", t).as_deref(), Some("http://localhost:8080/"));
        assert_eq!(shortcut_url("hello", t), None, "a plain word is not a shortcut");
        assert_eq!(shortcut_url("two words.com", t), None);
        assert_eq!(shortcut_url("", t), None);
        assert_eq!(shortcut_url("javascript:alert(1)", t), None);
        assert_eq!(shortcut_url("file:///etc/passwd", t), None);
    }

    #[test]
    fn icon_hosts_keep_www_and_origins_drop_paths() {
        assert_eq!(icon_host("https://www.Example.com/a").as_deref(), Some("www.example.com"));
        assert_eq!(icon_host("about:blank"), None);
        assert_eq!(origin_url("http://x.test:81/a/b?c").as_deref(), Some("http://x.test:81/"));
        assert_eq!(origin_url("ftp://x.test/"), None);
    }
}
