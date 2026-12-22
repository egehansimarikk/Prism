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
const WALLPAPER_EXTENSIONS: [&str; 3] = ["png", "jpg", "webp"];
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
    let wallpaper = wallpaper_address(&services::get().dir, &config);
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

/// `wallpaper?<mtime>` (relative to `prism://newtab/`) while a readable picture is set.
/// The query changes with the file, so a new picture is never shown from a stale copy.
fn wallpaper_address(dir: &Path, config: &Config) -> Option<String> {
    let path = wallpaper_file(dir, config)?;
    let changed = std::fs::metadata(path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("wallpaper?{}", changed.as_millis()))
}

/// The stored name is relative to the profile folder. Older versions stored an
/// absolute path, which `join` keeps as it is.
fn wallpaper_file(dir: &Path, config: &Config) -> Option<PathBuf> {
    config.appearance.newtab_wallpaper_path.as_deref().map(|name| dir.join(name))
}

/// `prism://newtab/wallpaper`: the picture with its real type; never cached.
pub fn wallpaper_response() -> Response {
    let services = services::get();
    wallpaper_response_for(&services.dir, &services.config())
}

fn wallpaper_response_for(dir: &Path, config: &Config) -> Response {
    match wallpaper_file(dir, config).map(|p| read_image(&p)) {
        Some(Ok((bytes, mime, _))) => Response::new(mime, bytes),
        _ => Response::error(404, "no wallpaper"),
    }
}

/// Delete the profile's copy of the picture, in every format it could have.
fn remove_wallpaper_files(dir: &Path) {
    for ext in WALLPAPER_EXTENSIONS {
        let _ = std::fs::remove_file(dir.join(format!("{WALLPAPER_STEM}.{ext}")));
    }
    let _ = std::fs::remove_dir_all(dir.join(WALLPAPER_STEM)); // the layout before 0.3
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
            remove_wallpaper_files(&services.dir);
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
    tiles_from(&db(), config.appearance.newtab_shortcut_rows)
}

fn tiles_from(db: &crate::storage::db::Database, rows: u8) -> Vec<Option<Tile>> {
    let slots = rows.clamp(1, 2) as usize * COLUMNS;
    let frequent = db.shortcut_candidates(FREQUENT_CANDIDATES).unwrap_or_default();
    if !frequent.is_empty() && let Err(err) = db.retire_default_pins() {
        eprintln!("prism: cannot retire default shortcuts: {err:#}");
    }
    let pins = db.pins().unwrap_or_default();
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

/// Keep a copy of `source` as `<dir>/wallpaper.<ext>`, replacing the previous one.
/// Returns the file name to store. The new copy is written before the old one goes.
fn install_wallpaper(source: &Path, dir: &Path) -> Result<String> {
    let (bytes, _, ext) = read_image(source)?;
    std::fs::create_dir_all(dir)?;
    let name = format!("{WALLPAPER_STEM}.{ext}");
    crate::profiles::write_atomic(&dir.join(&name), &bytes)?;
    for other in WALLPAPER_EXTENSIONS.iter().filter(|e| **e != ext) {
        let _ = std::fs::remove_file(dir.join(format!("{WALLPAPER_STEM}.{other}")));
    }
    let _ = std::fs::remove_dir_all(dir.join(WALLPAPER_STEM)); // the layout before 0.3
    Ok(name)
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
        let name = install_wallpaper(file.path(), &services.dir)?;
        services.update_config(|c| {
            c.appearance.newtab_wallpaper_path = Some(name);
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
    fn wallpapers_are_copied_into_the_profile_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("photo.JPEG");
        std::fs::write(&source, PNG).unwrap(); // a PNG with a misleading name
        let profile = dir.path().join("profile");
        let name = install_wallpaper(&source, &profile).unwrap();
        assert_eq!(name, "wallpaper.png");
        assert_eq!(std::fs::read(profile.join(&name)).unwrap(), PNG);
        // Choosing the installed copy again must not lose it.
        let again = install_wallpaper(&profile.join(&name), &profile).unwrap();
        assert_eq!(std::fs::read(profile.join(again)).unwrap(), PNG);
        std::fs::write(&source, "hello").unwrap();
        assert!(install_wallpaper(&source, &profile).is_err());
        assert!(profile.join("wallpaper.png").exists(), "a bad choice leaves the old picture");
        // A picture of another type replaces the old file instead of sitting beside it.
        std::fs::write(&source, b"\xff\xd8\xff\xe0\0\x10JFIF").unwrap();
        assert_eq!(install_wallpaper(&source, &profile).unwrap(), "wallpaper.jpg");
        assert!(!profile.join("wallpaper.png").exists());
        remove_wallpaper_files(&profile);
        assert!(!profile.join("wallpaper.jpg").exists());
    }

    #[test]
    fn the_scheme_serves_the_saved_wallpaper_with_its_real_type() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        assert_eq!(wallpaper_response_for(dir.path(), &config).status, 404, "none chosen");
        assert_eq!(wallpaper_address(dir.path(), &config), None);

        let source = dir.path().join("pick.bin");
        std::fs::write(&source, PNG).unwrap();
        config.appearance.newtab_wallpaper_path = Some(install_wallpaper(&source, dir.path()).unwrap());
        let response = wallpaper_response_for(dir.path(), &config);
        assert_eq!((response.status, response.mime, response.body.as_slice()), (200, "image/png", PNG));
        assert!(wallpaper_address(dir.path(), &config).unwrap().starts_with("wallpaper?"));

        // Reset: files gone, so the page gets no address and the scheme answers 404.
        remove_wallpaper_files(dir.path());
        assert_eq!(wallpaper_response_for(dir.path(), &config).status, 404);
        assert_eq!(wallpaper_address(dir.path(), &config), None);
    }

    #[test]
    fn a_stored_absolute_path_from_an_older_version_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.png");
        std::fs::write(&old, PNG).unwrap();
        let mut config = Config::default();
        config.appearance.newtab_wallpaper_path = Some(old.display().to_string());
        assert_eq!(wallpaper_response_for(Path::new("/nonexistent"), &config).status, 200);
    }

    #[test]
    fn imported_history_replaces_seed_tiles_across_both_rows_and_restarts() {
        use crate::importer::{self, Harvest, Visit};
        use crate::storage::db::Database;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prism.db");
        let db = Database::open(&path).unwrap();
        db.seed_default_pins().unwrap();
        db.set_pin(1, "https://www.youtube.com/", "Edited").unwrap();
        db.set_pin(9, "https://github.com/", "GitHub").unwrap();
        let history = (0..16).map(|i| Visit {
            url: format!("https://site{i}.test/page"), title: String::new(), visits: 20 - i, last: 1,
        }).collect();
        let vault = crate::vault::Vault::in_file(dir.path(), &db);
        importer::store(Harvest { history, ..Default::default() }, &db, &vault).unwrap();

        let tiles = tiles_from(&db, 2);
        assert_eq!(tiles_from(&db, 1), tiles[..8]);
        assert_eq!(urls(&tiles)[0], Some("https://site0.test/"));
        assert_eq!(tiles[1].as_ref().unwrap().label, "Edited");
        assert_eq!(urls(&tiles)[8], Some("https://site7.test/"));
        assert_eq!(urls(&tiles)[9], Some("https://github.com/"));
        assert_eq!(db.pins().unwrap().len(), 2);
        drop(db);

        let db = Database::open(&path).unwrap();
        assert!(!db.seed_default_pins().unwrap());
        assert_eq!(tiles_from(&db, 2), tiles);
        db.set_pin(0, "https://www.google.com/", "Google").unwrap();
        assert!(tiles_from(&db, 1)[0].as_ref().unwrap().pinned);
        db.clear_history(0).unwrap();
        assert_eq!(tiles_from(&db, 2).iter().flatten().count(), 3);
    }

    #[test]
    fn bookmarks_suggest_sites_until_history_is_available() {
        let db = crate::storage::db::Database::open_in_memory().unwrap();
        db.add_bookmark("Saved", "https://saved.test/page", "Imported").unwrap();
        assert!(!db.seed_default_pins().unwrap());
        let tiles = tiles_from(&db, 1);
        assert_eq!(urls(&tiles)[0], Some("https://saved.test/"));
        assert!(!tiles[0].as_ref().unwrap().pinned);
        db.record_visit("https://visited.test/", "Visited").unwrap();
        assert_eq!(urls(&tiles_from(&db, 1))[0], Some("https://visited.test/"));
    }

    #[test]
    fn look_and_shortcuts_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prism.db");
        {
            let db = crate::storage::db::Database::open(&path).unwrap();
            db.seed_default_pins().unwrap();
            let mut config = Config::default();
            config.appearance.newtab_theme = NewTabTheme::Midnight;
            config.appearance.newtab_wallpaper_dim = 0.6;
            config.appearance.newtab_shortcut_rows = 2;
            config.appearance.newtab_weather_enabled = true;
            config.appearance.newtab_weather_city = "Izmir".into();
            config.appearance.newtab_wallpaper_path = Some("wallpaper.webp".into());
            db.set_setting(crate::services::CONFIG_KEY, &config.to_json()).unwrap();
            db.set_pin(8, "https://mine.test/", "Mine").unwrap();
        }
        let db = crate::storage::db::Database::open(&path).unwrap();
        assert!(!db.seed_default_pins().unwrap(), "already seeded");
        let config = Config::from_json(&db.setting(crate::services::CONFIG_KEY).unwrap().unwrap());
        let a = &config.appearance;
        assert_eq!(
            (a.newtab_theme, a.newtab_wallpaper_dim, a.newtab_shortcut_rows, a.newtab_weather_enabled, a.newtab_weather_city.as_str()),
            (NewTabTheme::Midnight, 0.6, 2, true, "Izmir")
        );
        assert_eq!(a.newtab_wallpaper_path.as_deref(), Some("wallpaper.webp"));
        // A fresh profile shows its shortcuts straight away, before any history exists.
        let tiles = tiles_from(&db, 2);
        assert_eq!(tiles.iter().flatten().count(), crate::storage::topsites_db::DEFAULT_PINS.len() + 1);
        assert!(tiles[0].as_ref().unwrap().pinned);
        assert_eq!(tiles[8].as_ref().unwrap().url, "https://mine.test/");
    }
}
