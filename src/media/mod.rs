//! What is playing, for the media hub in the toolbar and, over MPRIS, for the
//! desktop (media keys, lock screen, Plasma's player widget).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::json;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use crate::cef_engine::cdp::{self, Origin};
use crate::cef_engine::{View, ViewId};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art: String,
    /// Seconds.
    pub position: f64,
    pub duration: f64,
    pub next: bool,
    pub previous: bool,
    pub audible: bool,
    #[serde(default)]
    pub gone: bool,
}

struct Session {
    view: View,
    origin: Origin,
    state: State,
    /// Higher = played more recently.
    order: u64,
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<ViewId, Session>,
    next: u64,
}

#[derive(Default)]
pub struct Media {
    inner: Mutex<Inner>,
    changed: tokio::sync::Notify,
}

impl Media {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn update(&self, view: &View, origin: Origin, state: State) {
        {
            let mut inner = self.lock();
            if state.gone {
                inner.sessions.remove(&view.id);
            } else {
                inner.next += 1;
                let next = inner.next;
                let previous = inner.sessions.get(&view.id);
                // A second, silent player must not push away the one that plays.
                if previous.is_some_and(|p| p.state.playing && !state.playing && p.origin.context != origin.context) {
                    return;
                }
                let started = state.playing && !previous.is_some_and(|p| p.state.playing);
                let order = if started { next } else { previous.map_or(0, |p| p.order) };
                inner.sessions.insert(view.id, Session { view: view.clone(), origin, state, order });
            }
        }
        self.notify();
    }

    pub fn forget(&self, view: ViewId) {
        let removed = self.lock().sessions.remove(&view);
        if removed.is_some() {
            self.notify();
        }
    }

    fn notify(&self) {
        self.changed.notify_one();
        crate::app::on_ui_thread(|app| app.media_changed());
    }

    pub fn is_audible(&self, view: ViewId) -> bool {
        self.lock().sessions.get(&view).is_some_and(|s| s.state.audible)
    }

    /// Most recently started first, playing before paused.
    pub fn list(&self) -> Vec<(ViewId, State)> {
        let inner = self.lock();
        let mut list: Vec<_> = inner.sessions.values().collect();
        list.sort_by_key(|s| (!s.state.playing, std::cmp::Reverse(s.order)));
        list.into_iter().map(|s| (s.view.id, s.state.clone())).collect()
    }

    fn current(&self) -> Option<(ViewId, State)> {
        self.list().into_iter().next()
    }

    /// `play`, `pause`, `toggle`, `next`, `previous` or `seek` (to `seconds`).
    pub fn command(&self, view: ViewId, what: &str, seconds: f64) {
        let target = self.lock().sessions.get(&view).map(|s| (s.view.clone(), s.origin.clone()));
        if let Some((view, origin)) = target {
            cdp::reply(&view, &origin, &json!({ "t": "media", "do": what, "to": seconds }));
        }
    }

    fn command_current(&self, what: &str, seconds: f64) {
        if let Some((view, _)) = self.current() {
            self.command(view, what, seconds);
        }
    }

    /// Offer the player on the session bus for as long as Prism runs.
    pub async fn serve(&'static self) -> zbus::Result<()> {
        let name = format!("org.mpris.MediaPlayer2.prism.instance{}", std::process::id());
        let bus = zbus::connection::Builder::session()?
            .serve_at(PATH, Root)?
            .serve_at(PATH, Player(self))?
            .build()
            .await?;
        let mut owned = false;
        loop {
            self.changed.notified().await;
            // No name on the bus while nothing plays: desktops would show an empty player.
            match (self.current().is_some(), owned) {
                (true, false) => {
                    bus.request_name(name.as_str()).await?;
                    owned = true;
                }
                (false, true) => {
                    bus.release_name(name.as_str()).await?;
                    owned = false;
                }
                _ => {}
            }
            if owned {
                let player = bus.object_server().interface::<_, Player>(PATH).await?;
                let (signals, player) = (player.signal_emitter(), player.get().await);
                player.metadata_changed(signals).await?;
                player.playback_status_changed(signals).await?;
                player.can_go_next_changed(signals).await?;
                player.can_go_previous_changed(signals).await?;
            }
        }
    }
}

const PATH: &str = "/org/mpris/MediaPlayer2";

struct Root;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {
        crate::app::on_ui_thread(|app| app.raise());
    }
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> &str {
        "Prism"
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "prism"
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player(&'static Media);

fn metadata(view: ViewId, state: &State) -> HashMap<String, OwnedValue> {
    let mut out = HashMap::new();
    let mut put = |key: &str, value: Value| {
        if let Ok(value) = value.try_to_owned() {
            out.insert(key.to_string(), value);
        }
    };
    if let Ok(track) = ObjectPath::try_from(format!("/org/prism/track/{view}")) {
        put("mpris:trackid", track.into());
    }
    put("xesam:title", state.title.as_str().into());
    put("xesam:artist", vec![state.artist.clone()].into());
    if !state.album.is_empty() {
        put("xesam:album", state.album.as_str().into());
    }
    if !state.art.is_empty() {
        put("mpris:artUrl", state.art.as_str().into());
    }
    if state.duration > 0.0 {
        put("mpris:length", micros(state.duration).into());
    }
    out
}

fn micros(seconds: f64) -> i64 {
    (seconds * 1_000_000.0) as i64
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn play(&self) {
        self.0.command_current("play", 0.0);
    }
    fn pause(&self) {
        self.0.command_current("pause", 0.0);
    }
    fn play_pause(&self) {
        self.0.command_current("toggle", 0.0);
    }
    fn stop(&self) {
        self.0.command_current("pause", 0.0);
    }
    fn next(&self) {
        self.0.command_current("next", 0.0);
    }
    fn previous(&self) {
        self.0.command_current("previous", 0.0);
    }
    fn seek(&self, offset: i64) {
        if let Some((view, state)) = self.0.current() {
            self.0.command(view, "seek", (state.position + offset as f64 / 1e6).max(0.0));
        }
    }
    fn set_position(&self, _track: ObjectPath<'_>, position: i64) {
        self.0.command_current("seek", position as f64 / 1e6);
    }
    fn open_uri(&self, _uri: String) {}

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        match self.0.current() {
            Some((_, s)) if s.playing => "Playing",
            Some(_) => "Paused",
            None => "Stopped",
        }
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        self.0.current().map(|(view, state)| metadata(view, &state)).unwrap_or_default()
    }
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        self.0.current().map_or(0, |(_, s)| micros(s.position))
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.0.current().is_some_and(|(_, s)| s.next)
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.0.current().is_some_and(|(_, s)| s.previous)
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.0.current().is_some_and(|(_, s)| s.duration > 0.0)
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_has_what_desktops_show() {
        let state = State { title: "Song".into(), artist: "Band".into(), duration: 61.5, ..State::default() };
        let map = metadata(3, &state);
        assert_eq!(map["mpris:length"], OwnedValue::from(61_500_000i64));
        assert!(map.contains_key("mpris:trackid") && map.contains_key("xesam:artist"));
        assert!(!map.contains_key("mpris:artUrl"), "empty values are left out");
    }
}
