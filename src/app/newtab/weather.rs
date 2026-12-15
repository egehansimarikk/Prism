//! The New Tab weather card: shows the cached forecast immediately and
//! refreshes it from Open-Meteo on the tokio runtime when it is stale.

use super::super::{App, post};
use crate::storage::db::now;
use crate::system::weather::{self, Cache, Weather};

/// What the page shows: `off`, `loading`, `ok` (with the forecast) or `error`.
pub(super) fn state_json(state: &str, weather: Option<&Weather>) -> String {
    serde_json::json!({ "state": state, "w": weather }).to_string()
}

impl App {
    fn push_weather(&self, state: &str, weather: Option<&Weather>) {
        self.engine.borrow_mut().set_newtab_weather(state_json(state, weather).into());
    }

    /// Bring the card up to date. With the widget off this does nothing (and
    /// no request is ever made). `force` refetches even a fresh result.
    pub(in crate::app) fn refresh_weather(&self, force: bool) {
        let (enabled, city) = {
            let config = self.config.borrow();
            (config.appearance.newtab_weather_enabled, config.appearance.newtab_weather_city.clone())
        };
        if !enabled {
            return self.push_weather("off", None);
        }
        if self.weather_cache.borrow().is_none() {
            *self.weather_cache.borrow_mut() = weather::load_cache();
        }
        let cached = self.weather_cache.borrow().clone();
        let for_city = cached.filter(|c| c.same_city(&city));
        match &for_city {
            Some(c) => self.push_weather("ok", Some(&c.weather)),
            None => self.push_weather("loading", None),
        }
        if !force && for_city.as_ref().is_some_and(|c| c.is_fresh(&city, now())) {
            return;
        }
        if self.weather_fetching.replace(true) {
            return;
        }
        let previous = self.weather_cache.borrow().clone();
        self.rt.spawn(async move {
            let result = weather::fetch(&city, previous.as_ref()).await;
            if let Ok(cache) = &result {
                weather::save_cache(cache);
            }
            post(move |app, _| app.weather_fetched(result));
        });
    }

    fn weather_fetched(&self, result: anyhow::Result<Cache>) {
        self.weather_fetching.set(false);
        let city = self.config.borrow().appearance.newtab_weather_city.clone();
        match result {
            Ok(cache) => {
                *self.weather_cache.borrow_mut() = Some(cache);
                // The city may have changed while the request ran.
                self.refresh_weather(false);
            }
            Err(err) => {
                eprintln!("prism: weather unavailable: {err:#}");
                let stale = self.weather_cache.borrow().clone().filter(|c| c.same_city(&city));
                match stale {
                    Some(c) => self.push_weather("ok", Some(&c.weather)),
                    None => self.push_weather("error", None),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_states_serialise_for_the_page() {
        assert_eq!(state_json("off", None), r#"{"state":"off","w":null}"#);
        let w = Weather { city: "Denizli".into(), temp: 5, high: 10, low: 2, icon: "rain".into(), label: "Rain".into() };
        let json: serde_json::Value = serde_json::from_str(&state_json("ok", Some(&w))).unwrap();
        assert_eq!(json["state"], "ok");
        assert_eq!((json["w"]["temp"].as_i64(), json["w"]["high"].as_i64(), json["w"]["low"].as_i64()), (Some(5), Some(10), Some(2)));
        assert_eq!(json["w"]["icon"], "rain");
    }
}
