//! What the New Tab page shows and changes: look, wallpaper, shortcut tiles
//! and weather. Runs on the API's worker threads, not on the UI thread.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};

use super::address::{self, Target};
use crate::cef_engine::pages::Response;
use crate::config::{Config, NewTabTheme};
use crate::services::{self, db};
use crate::storage::db::now;
use crate::storage::topsites_db::{FrequentSite, Pin, site_host};
use crate::system::{favicons, weather};

const MAX_WALLPAPER_BYTES: u64 = 32 * 1024 * 1024;
const WALLPAPER_STEM: &str = "wallpaper";
/// Tiles per row on the page.
const COLUMNS: usize = 8;
/// Visited pages considered for the fill (one tile per host).
const FREQUENT_CANDIDATES: usize = 200;

/// Hosts whose icon is being fetched.
static FETCHING: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static WEATHER: Mutex<Weather> = Mutex::new(Weather { cache: None, loaded: false, fetching: false, failed_at: 0 });

struct Weather {
    cache: Option<weather::Cache>,
    loaded: bool,
    fetching: bool,
    failed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Tile {
    url: String,
    label: String,
    host: String,
    pinned: bool,
    /// Address of the site's icon, once it is cached.
    icon: Option<String>,
}

// ---------------- The page's data ----------------

/// Everything the page needs. `pending` asks it to come back soon.
pub fn data() -> Value {
    let config = services::get().config();
    let mut pending = false;
    let mut icon = |host: Option<String>| -> Option<String> {
        let (url, waiting) = icon_url(&host?);
        pending |= waiting;
        url
    };
    let mut tiles = tiles(&config);
    for tile in tiles.iter_mut().flatten() {
        tile.icon = icon(icon_host(&tile.url));
    }
    let engine_icon = icon(icon_host(&config.general.search_engine_url.replace("%s", "x")));
    let (weather, loading) = weather_state(&config, false);
    let wallpaper = config.appearance.newtab_wallpaper_path.as_deref().and_then(|path| {
        let changed = std::fs::metadata(path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("wallpaper?{}", changed.as_millis()))
    });
    let (light, dark) = crate::palette::from_seed(&config.appearance.accent_hex);
    json!({
        "template": config.general.search_engine_url,
        "look": {
            "theme": config.appearance.newtab_theme, "dim": config.appearance.newtab_wallpaper_dim,
            "rows": config.appearance.newtab_shortcut_rows, "weather_enabled": config.appearance.newtab_weather_enabled,
            "weather_city": config.appearance.newtab_weather_city, "light": accent(&light), "dark": accent(&dark),
        },
        "wallpaper": wallpaper,
        "sites": { "tiles": tiles, "engine_icon": engine_icon },
        "weather": weather,
        "pending": pending || loading,
    })
}

pub fn accent(a: &crate::palette::Accent) -> Value {
    let hex = |c: slint::Color| format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue());
    json!({
        "primary": hex(a.primary), "on_primary": hex(a.on_primary),
        "primary_container": hex(a.primary_container), "on_primary_container": hex(a.on_primary_container),
        "secondary_container": hex(a.secondary_container), "on_secondary_container": hex(a.on_secondary_container),
    })
}

/// Address of a cached icon, and whether one is on its way.
fn icon_url(host: &str) -> (Option<String>, bool) {
    let dir = favicons::cache_dir();
    if favicons::cached(&dir, host).is_some() {
        return (Some(format!("icon?host={host}")), false);
    }
    if !favicons::needs_fetch(&dir, host) {
        return (None, false);
    }
    let started = FETCHING.lock().is_ok_and(|mut f| f.get_or_insert_default().insert(host.to_string()));
    if started {
        let host = host.to_string();
        services::get().runtime.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(20), favicons::fetch(&dir, &host)).await;
            if let Ok(mut fetching) = FETCHING.lock() {
                fetching.get_or_insert_default().remove(&host);
            }
        });
    }
    (None, true)
}

pub fn icon_response(host: &str) -> Response {
    use base64::Engine as _;
    let cached = favicons::cached(&favicons::cache_dir(), &host.to_ascii_lowercase());
    let bytes = cached.and_then(|url| base64::engine::general_purpose::STANDARD.decode(url.split_once(',')?.1).ok());
    match bytes.as_deref().and_then(favicons::sniff) {
        Some((mime, _)) => Response::new(mime, bytes.unwrap_or_default()),
        None => Response::error(404, "no icon"),
    }
}

pub fn wallpaper_response() -> Response {
    let path = services::get().config().appearance.newtab_wallpaper_path.clone();
    match path.map(|p| read_image(Path::new(&p))) {
        Some(Ok((bytes, mime, _))) => Response::new(mime, bytes),
        _ => Response::error(404, "no wallpaper"),
    }
}

/// What the page sent; the answer is the new [`data`].
pub fn act(message: &Value) -> Result<Value> {
    let services = services::get();
    let text = |key: &str| message[key].as_str().unwrap_or_default();
    let slot = message["slot"].as_u64().unwrap_or(0) as usize;
    match text("action") {
        "theme" => {
            let theme = NewTabTheme::from_id(text("theme")).context("unknown theme")?;
            if theme == NewTabTheme::CustomImage && services.config().appearance.newtab_wallpaper_path.is_none() {
                choose_wallpaper()?;
            } else {
                services.update_config(|c| c.appearance.newtab_theme = theme);
            }
        }
        "dim" => {
            let dim = crate::config::clamp_dim(message["value"].as_f64().unwrap_or(0.35) as f32);
            services.update_config(|c| c.appearance.newtab_wallpaper_dim = dim);
        }
        "rows" => services.update_config(|c| c.appearance.newtab_shortcut_rows = if message["value"] == 2 { 2 } else { 1 }),
        "choose-wallpaper" => choose_wallpaper()?,
        "reset-wallpaper" => {
            let _ = std::fs::remove_dir_all(services.dir.join(WALLPAPER_STEM));
            services.update_config(|c| {
                c.appearance.newtab_wallpaper_path = None;
                if c.appearance.newtab_theme == NewTabTheme::CustomImage {
                    c.appearance.newtab_theme = NewTabTheme::Default;
                }
            });
        }
        "weather" => {
            let city: String = text("city").trim().chars().take(crate::config::NEWTAB_WEATHER_CITY_MAX).collect();
            services.update_config(|c| {
                c.appearance.newtab_weather_enabled = message["enabled"] == true;
                if !city.is_empty() {
                    c.appearance.newtab_weather_city = city;
                }
            });
            if let Ok(mut weather) = WEATHER.lock() {
                weather.failed_at = 0;
            }
            weather_state(&services.config(), true);
        }
        "shortcut-add" => {
            let url = shortcut_url(text("url"))?;
            let config = services.config();
            let free = tiles(&config).iter().position(Option::is_none);
            let hint = if config.appearance.newtab_shortcut_rows == 1 { "Remove one, or show two rows." } else { "Remove one first." };
            let slot = free.ok_or_else(|| anyhow!("There is no room for another shortcut. {hint}"))?;
            db().set_pin(slot, &url, text("title"))?;
        }
        "shortcut-pin" => db().set_pin(slot, &shortcut_url(text("url"))?, text("title"))?,
        "shortcut-unpin" => db().unpin(slot)?,
        "shortcut-remove" => {
            let url = text("url");
            let db = db();
            // Only if the slot still holds that address, in case the page is out of date.
            if db.pins()?.iter().any(|p| p.slot == slot && p.url == url) {
                db.unpin(slot)?;
            }
            if let Some(host) = site_host(url) {
                db.hide_host(&host)?;
            }
        }
        other => bail!("unknown action {other:?}"),
    }
    Ok(data())
}

// ---------------- Shortcuts ----------------

fn tiles(config: &Config) -> Vec<Option<Tile>> {
    let slots = config.appearance.newtab_shortcut_rows.clamp(1, 2) as usize * COLUMNS;
    let db = db();
    let pins = db.pins().unwrap_or_default();
    let frequent = db.frequent_history(FREQUENT_CANDIDATES).unwrap_or_default();
    let hidden = db.hidden_hosts().unwrap_or_default();
    compose(&pins, &frequent, &hidden, slots)
}

/// `scheme://host[:port]/` of an http(s) URL.
fn origin_url(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| format!("{}/", u.origin().ascii_serialization()))
}

/// The host to fetch an icon from (the tile's own host, `www.` included).
fn icon_host(url: &str) -> Option<String> {
    url.starts_with("http").then(|| services::host_of(url)).filter(|h| !h.is_empty())
}

/// Lay out `slots` tiles. Pins keep their slot; the frequent sites fill the
/// rest in order, one per host, skipping hidden hosts and hosts that are pinned.
fn compose(pins: &[Pin], frequent: &[FrequentSite], hidden: &[String], slots: usize) -> Vec<Option<Tile>> {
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

/// A typed shortcut address as an http(s) URL; plain words are refused.
fn shortcut_url(input: &str) -> Result<String> {
    let url = match address::parse(input) {
        Some(Target::Url(url)) => url::Url::parse(&url).ok(),
        _ => None,
    };
    url.filter(|u| site_host(u.as_str()).is_some()).map(String::from).context("Enter a web address, like example.com.")
}

// ---------------- Wallpaper ----------------

/// The image's bytes, type and file extension. The file name may lie, the signature does not.
fn read_image(path: &Path) -> Result<(Vec<u8>, &'static str, &'static str)> {
    let size = std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?.len();
    if size > MAX_WALLPAPER_BYTES {
        bail!("The image is {} MiB; the limit is {} MiB.", size >> 20, MAX_WALLPAPER_BYTES >> 20);
    }
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    match favicons::sniff(&bytes) {
        Some((mime, ext)) if ["png", "jpg", "webp"].contains(&ext) => Ok((bytes, mime, ext)),
        _ => bail!("This is not a PNG, JPEG or WebP image."),
    }
}

/// Keep a copy of `source` in `dir`, replacing the previous one.
fn install_wallpaper(source: &Path, dir: &Path) -> Result<PathBuf> {
    let (bytes, _, ext) = read_image(source)?;
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    let target = dir.join(format!("{WALLPAPER_STEM}.{ext}"));
    crate::profiles::write_atomic(&target, &bytes)?;
    Ok(target)
}

fn choose_wallpaper() -> Result<()> {
    let services = services::get();
    let picked = services.runtime.block_on(async {
        let mut dialog =
            rfd::AsyncFileDialog::new().set_title("Choose a New Tab background").add_filter("Images", &["png", "jpg", "jpeg", "webp"]);
        if let Some(start) = dirs::picture_dir() {
            dialog = dialog.set_directory(start);
        }
        dialog.pick_file().await
    });
    if let Some(file) = picked {
        let path = install_wallpaper(file.path(), &services.dir.join(WALLPAPER_STEM))?;
        services.update_config(|c| {
            c.appearance.newtab_wallpaper_path = Some(path.display().to_string());
            c.appearance.newtab_theme = NewTabTheme::CustomImage;
        });
    }
    Ok(())
}

// ---------------- Weather ----------------

/// The card's state, and whether a newer one is on its way. No request is
/// ever made while the widget is off.
fn weather_state(config: &Config, force: bool) -> (Value, bool) {
    if !config.appearance.newtab_weather_enabled {
        return (json!({ "state": "off", "w": null }), false);
    }
    let city = config.appearance.newtab_weather_city.clone();
    let Ok(mut state) = WEATHER.lock() else { return (json!({ "state": "error", "w": null }), false) };
    if !state.loaded {
        state.loaded = true;
        state.cache = weather::load_cache();
    }
    let current = state.cache.clone().filter(|c| c.same_city(&city));
    let fresh = current.as_ref().is_some_and(|c| c.is_fresh(&city, now()));
    let failed = now() - state.failed_at < 300;
    if (!fresh || force) && !state.fetching && !failed {
        state.fetching = true;
        let previous = state.cache.clone();
        services::get().runtime.spawn(async move {
            let result = weather::fetch(&city, previous.as_ref()).await;
            let Ok(mut state) = WEATHER.lock() else { return };
            state.fetching = false;
            match result {
                Ok(cache) => {
                    weather::save_cache(&cache);
                    state.cache = Some(cache);
                }
                Err(err) => {
                    eprintln!("prism: weather unavailable: {err:#}");
                    state.failed_at = now();
                }
            }
        });
    }
    let name = match &current {
        Some(_) => "ok",
        None if state.fetching => "loading",
        None => "error",
    };
    (json!({ "state": name, "w": current.map(|c| c.weather) }), state.fetching)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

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
        let tiles = compose(
            &[pin(1, "https://pinned.test/x", "Mine"), pin(3, "https://other.test/", "")],
            &[freq("https://a.test/deep/page?q=1"), freq("https://b.test/"), freq("https://c.test/")],
            &[],
            8,
        );
        assert_eq!(
            urls(&tiles)[..5],
            [Some("https://a.test/"), Some("https://pinned.test/x"), Some("https://b.test/"), Some("https://other.test/"), Some("https://c.test/")]
        );
        assert!(tiles[5].is_none());
        assert_eq!(tiles[3].as_ref().unwrap().label, "other.test", "an untitled pin shows its host");
    }

    #[test]
    fn hosts_appear_once_and_hidden_or_pinned_hosts_are_skipped() {
        let tiles = compose(
            &[pin(0, "https://www.pinned.test/", "P"), pin(9, "https://far.test/", "Far")],
            &[freq("https://pinned.test/other"), freq("https://hidden.test/"), freq("https://www.dup.test/a"), freq("https://dup.test/b"),
              freq("file:///tmp/x"), freq("https://ok.test:8443/")],
            &["hidden.test".into()],
            8,
        );
        assert_eq!(urls(&tiles)[..3], [Some("https://www.pinned.test/"), Some("https://www.dup.test/"), Some("https://ok.test:8443/")]);
        assert!(tiles[3..].iter().all(Option::is_none));
    }

    #[test]
    fn shortcut_addresses_are_validated() {
        assert_eq!(shortcut_url("github.com").unwrap(), "https://github.com/");
        assert_eq!(shortcut_url(" http://localhost:3000/app ").unwrap(), "http://localhost:3000/app");
        for bad in ["hello", "two words.com", "", "javascript:alert(1)", "file:///etc/passwd", "prism://settings"] {
            assert!(shortcut_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn wallpapers_are_copied_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("photo.JPEG");
        std::fs::write(&source, PNG).unwrap(); // a PNG with a misleading name
        let store = dir.path().join("store");
        let path = install_wallpaper(&source, &store).unwrap();
        assert_eq!(path, store.join("wallpaper.png"));
        assert_eq!(std::fs::read(&path).unwrap(), PNG);
        // Choosing the installed copy again must not lose it.
        assert_eq!(std::fs::read(install_wallpaper(&path, &store).unwrap()).unwrap(), PNG);
        std::fs::write(&source, "hello").unwrap();
        assert!(install_wallpaper(&source, &store).is_err());
        assert!(path.exists(), "a bad choice leaves the old picture");
    }
}
