//! Weather for the New Tab card, from Open-Meteo (free, no API key).
//!
//! The only hosts contacted are `geocoding-api.open-meteo.com` and
//! `api.open-meteo.com`, and only while the widget is enabled. The result is
//! cached in `~/.cache/prism/weather.json` for 30 minutes, so opening a New Tab
//! never waits for the network.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

const GEOCODE_URL: &str = "https://geocoding-api.open-meteo.com/v1/search";
const FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";
const TIMEOUT: Duration = Duration::from_secs(8);
/// How long a fetched forecast is reused.
pub const CACHE_SECS: i64 = 30 * 60;

/// What the New Tab card shows. Serialised to the page as-is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Weather {
    pub city: String,
    /// Current, high and low temperatures in °C, rounded.
    pub temp: i32,
    pub high: i32,
    pub low: i32,
    /// An icon id understood by the page (see [`condition`]).
    pub icon: String,
    pub label: String,
}

/// The cached result and what it was looked up for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cache {
    /// The city as the user typed it.
    pub query: String,
    pub lat: f64,
    pub lon: f64,
    pub fetched_at: i64,
    pub weather: Weather,
}

impl Cache {
    /// Fresh enough to show without a request: same city, under 30 minutes old.
    pub fn is_fresh(&self, city: &str, now: i64) -> bool {
        self.same_city(city) && (0..CACHE_SECS).contains(&(now - self.fetched_at))
    }

    pub fn same_city(&self, city: &str) -> bool {
        self.query.trim().to_lowercase() == city.trim().to_lowercase()
    }
}

pub fn cache_path() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(|| PathBuf::from(".cache")).join("prism").join("weather.json")
}

pub fn load_cache() -> Option<Cache> {
    serde_json::from_slice(&std::fs::read(cache_path()).ok()?).ok()
}

pub fn save_cache(cache: &Cache) {
    let path = cache_path();
    let Some(dir) = path.parent() else { return };
    let tmp = path.with_extension("json.tmp");
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(&tmp, serde_json::to_vec(cache).unwrap_or_default())?;
        std::fs::rename(&tmp, &path)
    };
    if let Err(err) = write() {
        eprintln!("prism: could not save the weather cache: {err}");
    }
}

/// Icon id and label for a WMO weather code.
pub fn condition(code: i64, is_day: bool) -> (&'static str, &'static str) {
    let (icon, label) = match code {
        0 => (if is_day { "clear-day" } else { "clear-night" }, "Clear"),
        1 | 2 => (if is_day { "partly-day" } else { "partly-night" }, if code == 1 { "Mostly clear" } else { "Partly cloudy" }),
        3 => ("cloudy", "Cloudy"),
        45 | 48 => ("fog", "Fog"),
        51..=57 => ("drizzle", "Drizzle"),
        61..=67 | 80..=82 => ("rain", "Rain"),
        71..=77 | 85 | 86 => ("snow", "Snow"),
        95..=99 => ("thunder", "Thunderstorm"),
        _ => ("cloudy", "Cloudy"),
    };
    (icon, label)
}

/// `(display name, latitude, longitude)` of the first geocoding result.
pub fn parse_geocode(json: &serde_json::Value) -> Option<(String, f64, f64)> {
    let first = json.get("results")?.as_array()?.first()?;
    Some((first.get("name")?.as_str()?.to_string(), first.get("latitude")?.as_f64()?, first.get("longitude")?.as_f64()?))
}

pub fn parse_forecast(json: &serde_json::Value, city: &str) -> Option<Weather> {
    let current = json.get("current")?;
    let daily = json.get("daily")?;
    let temp = current.get("temperature_2m")?.as_f64()?;
    let code = current.get("weather_code")?.as_i64()?;
    let is_day = current.get("is_day").and_then(|d| d.as_i64()).unwrap_or(1) != 0;
    let high = daily.get("temperature_2m_max")?.as_array()?.first()?.as_f64()?;
    let low = daily.get("temperature_2m_min")?.as_array()?.first()?.as_f64()?;
    let (icon, label) = condition(code, is_day);
    Some(Weather {
        city: city.to_string(),
        temp: temp.round() as i32,
        high: high.round() as i32,
        low: low.round() as i32,
        icon: icon.into(),
        label: label.into(),
    })
}

/// Look up `city` (reusing the coordinates in `previous` when it is the same
/// city) and fetch today's forecast.
pub async fn fetch(city: &str, previous: Option<&Cache>) -> Result<Cache> {
    let client = super::plain_client(TIMEOUT)?;
    let (name, lat, lon) = match previous.filter(|c| c.same_city(city)) {
        Some(c) => (c.weather.city.clone(), c.lat, c.lon),
        None => {
            let json: serde_json::Value = client
                .get(GEOCODE_URL)
                .query(&[("name", city), ("count", "1"), ("language", "en"), ("format", "json")])
                .send()
                .await
                .context("could not reach Open-Meteo")?
                .error_for_status()?
                .json()
                .await?;
            parse_geocode(&json).ok_or_else(|| anyhow!("no place named {city:?}"))?
        }
    };
    let json: serde_json::Value = client
        .get(FORECAST_URL)
        .query(&[
            ("latitude", lat.to_string()),
            ("longitude", lon.to_string()),
            ("current", "temperature_2m,weather_code,is_day".into()),
            ("daily", "temperature_2m_max,temperature_2m_min".into()),
            ("timezone", "auto".into()),
            ("forecast_days", "1".into()),
        ])
        .send()
        .await
        .context("could not reach Open-Meteo")?
        .error_for_status()?
        .json()
        .await?;
    let weather = parse_forecast(&json, &name).ok_or_else(|| anyhow!("unexpected forecast response"))?;
    Ok(Cache { query: city.trim().to_string(), lat, lon, fetched_at: crate::storage::db::now(), weather })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cache(fetched_at: i64) -> Cache {
        Cache {
            query: "Denizli".into(),
            lat: 37.78,
            lon: 29.09,
            fetched_at,
            weather: Weather { city: "Denizli".into(), temp: 5, high: 10, low: 2, icon: "cloudy".into(), label: "Cloudy".into() },
        }
    }

    #[test]
    fn open_meteo_responses_parse() {
        let geo = json!({"results": [{"id": 1, "name": "Denizli", "latitude": 37.7765, "longitude": 29.0864, "country": "Turkey"}]});
        assert_eq!(parse_geocode(&geo), Some(("Denizli".into(), 37.7765, 29.0864)));
        assert_eq!(parse_geocode(&json!({"generationtime_ms": 0.2})), None, "no results key = unknown place");
        assert_eq!(parse_geocode(&json!({"results": []})), None);

        let forecast = json!({
            "current": {"time": "2026-12-15T12:00", "temperature_2m": 4.6, "weather_code": 61, "is_day": 1},
            "daily": {"temperature_2m_max": [9.6], "temperature_2m_min": [1.5]}
        });
        let w = parse_forecast(&forecast, "Denizli").unwrap();
        assert_eq!((w.temp, w.high, w.low), (5, 10, 2));
        assert_eq!((w.icon.as_str(), w.label.as_str()), ("rain", "Rain"));
        assert!(parse_forecast(&json!({"current": {}}), "x").is_none());
        let negative = json!({"current": {"temperature_2m": -3.4, "weather_code": 0, "is_day": 0},
                              "daily": {"temperature_2m_max": [-1.0], "temperature_2m_min": [-6.5]}});
        let w = parse_forecast(&negative, "Oslo").unwrap();
        assert_eq!((w.temp, w.high, w.low, w.icon.as_str()), (-3, -1, -7, "clear-night"));
    }

    #[test]
    fn wmo_codes_map_to_icons() {
        assert_eq!(condition(0, true).0, "clear-day");
        assert_eq!(condition(2, false).0, "partly-night");
        assert_eq!(condition(3, true).0, "cloudy");
        assert_eq!(condition(45, true).0, "fog");
        assert_eq!(condition(53, true).0, "drizzle");
        assert_eq!(condition(81, true).0, "rain");
        assert_eq!(condition(75, true).0, "snow");
        assert_eq!(condition(96, true).0, "thunder");
        assert_eq!(condition(1234, true).0, "cloudy", "unknown codes fall back");
    }

    #[test]
    fn cache_freshness() {
        let c = cache(1_000);
        assert!(c.is_fresh("Denizli", 1_000 + 29 * 60));
        assert!(!c.is_fresh("Denizli", 1_000 + 31 * 60));
        assert!(c.is_fresh("  denizli ", 1_000 + 60), "the city compares case-insensitively");
        assert!(!c.is_fresh("Izmir", 1_000 + 60), "another city is never fresh");
        assert!(!c.is_fresh("Denizli", 500), "a cache from the future is stale");
    }
}
