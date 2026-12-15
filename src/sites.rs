//! What the user decided for individual sites, and the https upgrade.
//!
//! The table is kept in memory because CEF's IO thread asks for it on every
//! request. Choices Chromium enforces itself (cookies, notifications …) are
//! handed to its content settings.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, RwLock};

use cef::*;

use crate::cef_engine::on_ui;
use crate::config::Config;
use crate::services::{db, host_of};
use crate::storage::db::Database;

pub const SHIELD: &str = "shield";
pub const ZOOM: &str = "zoom";
pub const CAMERA: &str = "camera";
pub const MICROPHONE: &str = "microphone";
pub const POPUPS: &str = "popups";
pub const COOKIES: &str = "cookies";
pub const NOTIFICATIONS: &str = "notifications";
pub const LOCATION: &str = "location";
pub const JAVASCRIPT: &str = "javascript";
pub const NO_PASSWORDS: &str = "never_save_passwords";

/// Permissions shown in the site popover.
pub const PERMISSIONS: [(&str, &str); 7] = [
    (COOKIES, "Cookies"),
    (JAVASCRIPT, "JavaScript"),
    (CAMERA, "Camera"),
    (MICROPHONE, "Microphone"),
    (LOCATION, "Location"),
    (NOTIFICATIONS, "Notifications"),
    (POPUPS, "Pop-ups and redirects"),
];

type Table = HashMap<String, HashMap<String, String>>;

#[derive(Default)]
pub struct Sites {
    table: RwLock<Table>,
    /// Hosts whose https version failed in this session.
    http_only: Mutex<HashSet<String>>,
}

fn content_type(key: &str) -> Option<ContentSettingTypes> {
    Some(match key {
        COOKIES => ContentSettingTypes::COOKIES,
        JAVASCRIPT => ContentSettingTypes::JAVASCRIPT,
        NOTIFICATIONS => ContentSettingTypes::NOTIFICATIONS,
        LOCATION => ContentSettingTypes::GEOLOCATION,
        POPUPS => ContentSettingTypes::POPUPS,
        _ => return None,
    })
}

fn push_to_chromium(host: &str, key: &str, value: Option<&str>) {
    let Some(kind) = content_type(key) else { return };
    let value = match value {
        Some("allow") => ContentSettingValues::ALLOW,
        Some("block") => ContentSettingValues::BLOCK,
        _ => ContentSettingValues::DEFAULT,
    };
    let urls = [format!("https://{host}/"), format!("http://{host}/")];
    on_ui(move || {
        let Some(context) = request_context_get_global_context() else { return };
        for url in &urls {
            // Cookies are decided by the cookie's own site, everything else by the page.
            context.set_content_setting(Some(&url.as_str().into()), Some(&url.as_str().into()), kind, value);
        }
    });
}

impl Sites {
    pub fn load(db: &Database) -> Self {
        let mut table = Table::new();
        for (host, key, value) in db.site_settings().unwrap_or_default() {
            table.entry(host).or_default().insert(key, value);
        }
        Self { table: RwLock::new(table), http_only: Mutex::default() }
    }

    /// Re-apply everything Chromium needs to know. After the engine started.
    pub fn apply(&self, config: &Config) {
        for (host, settings) in self.table.read().unwrap_or_else(|e| e.into_inner()).iter() {
            for (key, value) in settings {
                push_to_chromium(host, key, Some(value));
            }
        }
        self.apply_global(config);
    }

    pub fn apply_global(&self, config: &Config) {
        // 1 = block third-party cookies, 0 = allow.
        let mode = i32::from(config.privacy.block_third_party_cookies);
        on_ui(move || {
            let (Some(context), Some(value)) = (request_context_get_global_context(), value_create()) else { return };
            value.set_int(mode);
            // CEF refuses the call (returning 0, no message) unless `error` points at a
            // real string, so it must not be `CefString::default()`.
            let mut error = CefString::from("");
            let ok = context.set_preference(Some(&"profile.cookie_controls_mode".into()), Some(&mut value.clone()), Some(&mut error));
            if ok != 1 {
                eprintln!("prism: third-party cookie blocking could not be set: {error}");
            }
        });
    }

    pub fn get(&self, host: &str, key: &str) -> Option<String> {
        self.table.read().ok()?.get(host)?.get(key).cloned()
    }

    pub fn set(&self, host: &str, key: &str, value: Option<&str>) {
        if host.is_empty() {
            return;
        }
        self.remember(host, key, value);
        if let Err(err) = db().set_site_setting(host, key, value) {
            eprintln!("prism: a site setting was not saved: {err:#}");
        }
        push_to_chromium(host, key, value);
    }

    fn remember(&self, host: &str, key: &str, value: Option<&str>) {
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        match value {
            Some(value) => drop(table.entry(host.to_string()).or_default().insert(key.into(), value.into())),
            None => {
                if let Some(settings) = table.get_mut(host) {
                    settings.remove(key);
                }
            }
        }
    }

    /// Is blocking on for the page at `url`?
    pub fn shield_on(&self, url: &str) -> bool {
        crate::services::try_get().is_none_or(|s| s.config().privacy.adblock_enabled)
            && self.get(&host_of(url), SHIELD).as_deref() != Some("off")
    }

    pub fn popups_allowed(&self, url: &str) -> bool {
        url.starts_with("prism://") || self.get(&host_of(url), POPUPS).as_deref() == Some("allow")
    }

    /// The remembered answer to a camera/microphone request, if there is one for all of it.
    pub fn media_choice(&self, origin: &str, camera: bool, microphone: bool) -> Option<bool> {
        let host = host_of(origin);
        let wanted = [(camera, CAMERA), (microphone, MICROPHONE)];
        let answers: Vec<Option<String>> = wanted.iter().filter(|(w, _)| *w).map(|(_, key)| self.get(&host, key)).collect();
        if answers.iter().any(|a| a.as_deref() == Some("block")) {
            return Some(false);
        }
        (!answers.is_empty() && answers.iter().all(|a| a.as_deref() == Some("allow"))).then_some(true)
    }

    pub fn zoom(&self, url: &str, default: f64) -> f64 {
        self.get(&host_of(url), ZOOM).and_then(|z| z.parse().ok()).filter(|z| (0.25..=5.0).contains(z)).unwrap_or(default)
    }

    /// The https version of a plain-http address, if it should be tried.
    pub fn upgrade(&self, url: &str) -> Option<String> {
        if !crate::services::try_get().is_some_and(|s| s.config().privacy.https_upgrade) {
            return None;
        }
        let secure = https_version(url)?;
        let known_http = self.http_only.lock().is_ok_and(|hosts| hosts.contains(&host_of(url)));
        (!known_http).then_some(secure)
    }

    pub fn allow_http(&self, url: &str) {
        if let Ok(mut hosts) = self.http_only.lock() {
            hosts.insert(host_of(url));
        }
    }
}

/// Plain-http addresses on the public web, with https instead. Local names,
/// IP addresses and explicit ports are left alone.
fn https_version(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "http" || parsed.port().is_some() {
        return None;
    }
    let Some(url::Host::Domain(host)) = parsed.host() else { return None };
    if !host.contains('.') || [".localhost", ".local", ".internal", ".home.arpa", ".lan", ".test", ".onion"].iter().any(|s| host.ends_with(s)) {
        return None;
    }
    parsed.set_scheme("https").ok()?;
    Some(parsed.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_http_sites_are_upgraded() {
        assert_eq!(https_version("http://example.com/a?b#c").as_deref(), Some("https://example.com/a?b#c"));
        for url in ["https://example.com/", "http://localhost/", "http://router.lan/", "http://192.168.1.1/", "http://example.com:8080/", "http://nas/"] {
            assert_eq!(https_version(url), None, "{url}");
        }
    }

    #[test]
    fn choices_are_remembered_per_host() {
        let sites = Sites::default();
        assert_eq!(sites.media_choice("https://meet.test/", true, true), None);
        sites.remember("meet.test", CAMERA, Some("allow"));
        assert_eq!(sites.media_choice("https://meet.test/", true, false), Some(true));
        assert_eq!(sites.media_choice("https://meet.test/", true, true), None, "the microphone was never decided");
        sites.remember("meet.test", MICROPHONE, Some("block"));
        assert_eq!(sites.media_choice("https://meet.test/", true, true), Some(false));
        sites.remember("meet.test", MICROPHONE, None);
        assert_eq!(sites.get("meet.test", MICROPHONE), None);
        sites.remember("a.test", ZOOM, Some("1.25"));
        assert_eq!((sites.zoom("https://a.test/x", 1.0), sites.zoom("https://b.test/", 0.9)), (1.25, 0.9));
        sites.remember("a.test", ZOOM, Some("900"));
        assert_eq!(sites.zoom("https://a.test/x", 1.0), 1.0);
    }
}
