//! Ad, tracker and cookie-banner blocking.
//!
//! Brave's filter engine decides about every request (on CEF's IO thread) and
//! supplies the cosmetic rules and scriptlets for each page. Snapshots of the
//! lists are part of the binary, so blocking works from the first page on,
//! offline included; newer versions are downloaded in the background.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use adblock::lists::{FilterSet, ParseOptions};
use adblock::request::Request;
use adblock::resources::{PermissionMask, Resource};
use adblock::Engine;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::Digest;

use crate::config::Privacy;
use crate::services::{self, host_of};

pub struct List {
    pub id: &'static str,
    pub title: &'static str,
    pub url: &'static str,
    snapshot: &'static [u8],
    /// Switched with "Reject cookie banners" rather than on its own.
    cookies: bool,
    /// uBlock Origin's own lists may use its trusted scriptlets.
    trusted: bool,
    /// On by default only for this language.
    language: Option<&'static str>,
}

macro_rules! snapshot {
    ($name:literal) => {
        include_bytes!(concat!("../../assets/filters/", $name, ".gz"))
    };
}

pub const LISTS: [List; 7] = [
    List { id: "easylist", title: "EasyList (ads)", url: "https://easylist.to/easylist/easylist.txt",
           snapshot: snapshot!("easylist.txt"), cookies: false, trusted: false, language: None },
    List { id: "easyprivacy", title: "EasyPrivacy (trackers)", url: "https://easylist.to/easylist/easyprivacy.txt",
           snapshot: snapshot!("easyprivacy.txt"), cookies: false, trusted: false, language: None },
    List { id: "ubo", title: "uBlock filters", url: "https://ublockorigin.github.io/uAssets/filters/filters.min.txt",
           snapshot: snapshot!("ubo.txt"), cookies: false, trusted: true, language: None },
    List { id: "ubo-quick", title: "uBlock quick fixes", url: "https://ublockorigin.github.io/uAssets/filters/quick-fixes.min.txt",
           snapshot: snapshot!("ubo-quick.txt"), cookies: false, trusted: true, language: None },
    List { id: "cookies", title: "EasyList Cookie List", url: "https://secure.fanboy.co.nz/fanboy-cookiemonster.txt",
           snapshot: snapshot!("cookies.txt"), cookies: true, trusted: false, language: None },
    List { id: "ubo-cookies", title: "uBlock cookie notices", url: "https://ublockorigin.github.io/uAssets/filters/annoyances-cookies.txt",
           snapshot: snapshot!("ubo-cookies.txt"), cookies: true, trusted: true, language: None },
    List { id: "turkish", title: "AdGuard Turkish", url: "https://filters.adtidy.org/extension/ublock/filters/13.txt",
           snapshot: snapshot!("turkish.txt"), cookies: false, trusted: false, language: Some("tr") },
];
const RESOURCES_URL: &str = "https://raw.githubusercontent.com/brave/adblock-resources/master/dist/resources.json";
const RESOURCES: &[u8] = snapshot!("resources.json");
const UPDATE_EVERY: u64 = 24 * 3600;
const MAX_LIST: usize = 24 << 20;

impl List {
    pub fn enabled(&self, privacy: &Privacy) -> bool {
        if self.cookies {
            return privacy.reject_cookie_banners;
        }
        privacy.lists.get(self.id).copied().unwrap_or_else(|| self.language.is_none_or(|l| system_language().starts_with(l)))
    }
}

fn system_language() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|v| std::env::var(v).ok().filter(|v| !v.is_empty())).unwrap_or_default()
}

fn gunzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes).read_to_end(&mut out)?;
    Ok(out)
}

/// What a page's content script needs to hide.
#[derive(Debug, Default, Serialize)]
pub struct Cosmetic {
    pub hide: Vec<String>,
    /// `selector { declarations }` rules.
    pub style: Vec<String>,
    pub exceptions: Vec<String>,
    /// Do not apply generic rules on this page.
    pub generic: bool,
}

pub struct Adblock {
    dir: PathBuf,
    engine: RwLock<Option<Arc<Engine>>>,
    /// Blocked since the profile was created (including earlier sessions).
    total: AtomicU64,
    building: Mutex<()>,
}

impl Adblock {
    pub fn new(dir: PathBuf, total: u64) -> Self {
        Self { dir, engine: RwLock::default(), total: AtomicU64::new(total), building: Mutex::default() }
    }

    fn engine(&self) -> Option<Arc<Engine>> {
        self.engine.read().ok()?.clone()
    }

    pub fn total_blocked(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub fn count_blocked(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
    }

    fn list_text(&self, id: &str, snapshot: &[u8]) -> Result<Vec<u8>> {
        match std::fs::read(self.dir.join(id)) {
            Ok(text) => Ok(text),
            Err(_) => gunzip(snapshot),
        }
    }

    /// Build the engine for these settings, from a compiled cache if one fits.
    /// Takes about a second without the cache; call it off the UI thread.
    pub fn rebuild(&self, privacy: &Privacy) -> Result<()> {
        let _one_at_a_time = self.building.lock();
        let mut inputs: Vec<(Vec<u8>, bool)> = Vec::new();
        let mut hash = sha2::Sha256::new();
        hash.update(concat!("adblock-0.12/", env!("CARGO_PKG_VERSION")));
        for list in LISTS.iter().filter(|l| l.enabled(privacy)) {
            let text = self.list_text(list.id, list.snapshot)?;
            hash.update(list.id);
            hash.update(&text);
            inputs.push((text, list.trusted));
        }
        hash.update(&privacy.custom_filters);
        let tag: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();

        let cache = self.dir.join("engine.bin");
        let cached = std::fs::read(self.dir.join("engine.tag")).is_ok_and(|t| t == tag.as_bytes());
        let mut engine = Engine::default();
        let loaded = cached && std::fs::read(&cache).is_ok_and(|bytes| engine.deserialize(&bytes).is_ok());
        if !loaded {
            let mut set = FilterSet::new(false);
            for (text, trusted) in &inputs {
                let permissions = PermissionMask::from_bits(u8::from(*trusted));
                set.add_filter_list(&String::from_utf8_lossy(text), ParseOptions { permissions, ..Default::default() });
            }
            // The user's own rules may do anything.
            set.add_filter_list(&privacy.custom_filters, ParseOptions { permissions: PermissionMask::from_bits(1), ..Default::default() });
            engine = Engine::from_filter_set(set, true);
            let _ = std::fs::remove_file(self.dir.join("engine.tag"));
            crate::profiles::write_atomic(&cache, &engine.serialize())?;
            crate::profiles::write_atomic(&self.dir.join("engine.tag"), tag.as_bytes())?;
        }
        let resources: Vec<Resource> = serde_json::from_slice(&self.list_text("resources.json", RESOURCES)?)?;
        engine.use_resources(resources);
        if let Ok(mut slot) = self.engine.write() {
            *slot = Some(Arc::new(engine));
        }
        Ok(())
    }

    /// Download lists older than a day. True if anything changed.
    pub async fn update(&self, force: bool) -> Result<bool> {
        std::fs::create_dir_all(&self.dir)?;
        let client = crate::system::plain_client(std::time::Duration::from_secs(60))?;
        let sources = LISTS.iter().map(|l| (l.id, l.url)).chain([("resources.json", RESOURCES_URL)]);
        let mut changed = false;
        for (id, url) in sources {
            let path = self.dir.join(id);
            if !force && fresh(&path) {
                continue;
            }
            match download(&client, url, id).await {
                Ok(text) => {
                    changed |= std::fs::read(&path).map_or(true, |old| old != text);
                    crate::profiles::write_atomic(&path, &text)?;
                }
                // Offline or a server problem: the copy we have keeps working.
                Err(err) => eprintln!("prism: {id} was not updated: {err:#}"),
            }
        }
        Ok(changed)
    }

    /// Should this request be cancelled? `page` is the address in the tab.
    pub fn blocks(&self, url: &str, page: &str, kind: &str) -> bool {
        if !(url.starts_with("http") || url.starts_with("ws")) || !services::get().sites.shield_on(page) {
            return false;
        }
        self.matches(url, page, kind)
    }

    fn matches(&self, url: &str, page: &str, kind: &str) -> bool {
        let Some(engine) = self.engine() else { return false };
        Request::new(url, page, kind).is_ok_and(|request| engine.check_network_request(&request).matched)
    }

    /// Scriptlets for a document, to run in the page's own world.
    pub fn page_script(&self, url: &str, page: &str) -> String {
        if !url.starts_with("http") || !services::get().sites.shield_on(page) {
            return String::new();
        }
        self.engine().map(|e| e.url_cosmetic_resources(url).injected_script).unwrap_or_default()
    }

    pub fn cosmetic(&self, url: &str, page: &str) -> Cosmetic {
        if !services::get().sites.shield_on(page) {
            return Cosmetic::default();
        }
        self.cosmetic_rules(url)
    }

    fn cosmetic_rules(&self, url: &str) -> Cosmetic {
        let Some(engine) = self.engine() else { return Cosmetic::default() };
        let found = engine.url_cosmetic_resources(url);
        let style = found
            .procedural_actions
            .iter()
            .filter_map(|json| serde_json::from_str::<adblock::cosmetic_filter_cache::ProceduralOrActionFilter>(json).ok())
            .filter_map(|filter| filter.as_css())
            .map(|(selector, declarations)| format!("{selector}{{{declarations}}}"))
            .collect();
        Cosmetic {
            hide: found.hide_selectors.into_iter().collect(),
            style,
            exceptions: found.exceptions.into_iter().collect(),
            generic: !found.generichide,
        }
    }

    /// Generic rules for classes and ids that appeared on a page.
    pub fn generic(&self, classes: &[String], ids: &[String], exceptions: &[String]) -> Vec<String> {
        let exceptions = exceptions.iter().cloned().collect();
        self.engine().map(|e| e.hidden_class_id_selectors(classes, ids, &exceptions)).unwrap_or_default()
    }
}

fn fresh(path: &Path) -> bool {
    path.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < UPDATE_EVERY))
}

async fn download(client: &reqwest::Client, url: &str, id: &str) -> Result<Vec<u8>> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_LIST {
            bail!("the list is too large");
        }
    }
    let plausible = if id.ends_with(".json") {
        serde_json::from_slice::<Vec<Resource>>(&body).is_ok()
    } else {
        // Not an error page of some proxy.
        let start = String::from_utf8_lossy(&body[..body.len().min(512)]).to_lowercase();
        (start.starts_with('!') || start.starts_with('[')) && !start.contains("<html")
    };
    plausible.then_some(body).with_context(|| format!("{} did not send a filter list", host_of(url)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(privacy: &Privacy) -> (tempfile::TempDir, Adblock) {
        let dir = tempfile::tempdir().unwrap();
        let adblock = Adblock::new(dir.path().to_path_buf(), 0);
        adblock.rebuild(privacy).unwrap();
        (dir, adblock)
    }

    #[test]
    fn the_built_in_lists_block_ads_trackers_and_banners_offline() {
        let (dir, a) = built(&Privacy { custom_filters: "||custom.test^".into(), ..Privacy::default() });
        let page = "https://news.example/";
        assert!(a.matches("https://securepubads.g.doubleclick.net/tag/js/gpt.js", page, "script"));
        assert!(a.matches("https://www.google-analytics.com/analytics.js", page, "script"));
        assert!(a.matches("https://custom.test/x.png", page, "image"));
        assert!(!a.matches("https://news.example/app.js", page, "script"));
        let generic = a.generic(&["ad--banner".into()], &["onetrust-banner-sdk".into()], &[]);
        assert!(generic.iter().any(|s| s.contains("ad--banner")), "{generic:?}");
        assert!(generic.iter().any(|s| s.contains("onetrust")), "{generic:?}");
        assert!(!a.cosmetic_rules("https://www.youtube.com/").hide.is_empty());

        // The compiled cache gives the same answers.
        assert!(dir.path().join("engine.bin").exists());
        let again = Adblock::new(dir.path().to_path_buf(), 7);
        again.rebuild(&Privacy { custom_filters: "||custom.test^".into(), ..Privacy::default() }).unwrap();
        assert!(again.matches("https://custom.test/x.png", page, "image"));
        again.count_blocked();
        assert_eq!(again.total_blocked(), 8);
    }

    #[test]
    fn lists_follow_the_settings() {
        let cookies = LISTS.iter().find(|l| l.id == "cookies").unwrap();
        assert!(cookies.enabled(&Privacy::default()));
        assert!(!cookies.enabled(&Privacy { reject_cookie_banners: false, ..Privacy::default() }));
        let easy = &LISTS[0];
        assert!(!easy.enabled(&Privacy { lists: [("easylist".to_string(), false)].into(), ..Privacy::default() }));
    }
}
