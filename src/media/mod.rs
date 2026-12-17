//! What is playing, for the media hub in the toolbar and, over MPRIS, for the
//! desktop (media keys, lock screen, Plasma's player widget).

pub mod art;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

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
    /// The address of the document with the player.
    #[serde(default)]
    pub page: String,
    /// Seconds.
    pub position: f64,
    pub duration: f64,
    /// Endless: there is no duration and nothing to seek in.
    #[serde(default)]
    pub live: bool,
    pub next: bool,
    pub previous: bool,
    pub audible: bool,
    #[serde(default)]
    pub gone: bool,
    /// 0.0 to 1.0.
    #[serde(default = "full_volume")]
    pub volume: f64,
}

fn full_volume() -> f64 {
    1.0
}

/// The MPRIS `PlaybackStatus` of the session the desktop controls.
fn playback_status(current: Option<&State>) -> &'static str {
    match current {
        Some(s) if s.playing => "Playing",
        Some(_) => "Paused",
        None => "Stopped",
    }
}

/// `file://` URI of a cached artwork file, as desktops expect `mpris:artUrl`.
fn art_uri(path: &std::path::Path) -> Option<String> {
    url::Url::from_file_path(path).ok().map(String::from)
}

/// Where a seek to `seconds` lands, or `None` when the player cannot be sought (live, or of
/// unknown length).
pub fn seek_target(seconds: f64, duration: f64) -> Option<f64> {
    (seconds.is_finite() && duration.is_finite() && duration > 0.0).then(|| seconds.clamp(0.0, duration))
}

fn art_dir() -> Option<std::path::PathBuf> {
    dirs::cache_dir().map(|d| d.join("prism"))
}

/// `mpris-art.<hash of the url>.<ext>`: a new name per picture, so that desktops reload it.
fn art_file_name(url: &str, content_type: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash: String = Sha256::digest(url.as_bytes()).iter().take(6).map(|b| format!("{b:02x}")).collect();
    let ext = match content_type.split(';').next().unwrap_or("").trim() {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/avif" => "avif",
        "image/svg+xml" => "svg",
        _ => "jpg",
    };
    format!("mpris-art.{hash}.{ext}")
}

const ART_MAX_BYTES: usize = 8 * 1024 * 1024;

struct Found {
    url: String,
    content_type: String,
    body: Vec<u8>,
    pictures: Option<art::Pictures>,
}

async fn download(client: &reqwest::Client, url: &str) -> anyhow::Result<(String, Vec<u8>)> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let kind = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if !kind.is_empty() && !kind.starts_with("image/") {
        anyhow::bail!("not an image ({kind})");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        anyhow::ensure!(body.len() <= ART_MAX_BYTES, "artwork too large");
    }
    Ok((kind, body))
}

/// The first of `candidates` that can be decoded. Failing that, the first that downloaded at all:
/// the desktop may know a format that Prism does not.
async fn find_art(candidates: &[String]) -> Option<Found> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).user_agent(concat!("Prism/", env!("CARGO_PKG_VERSION"))).build().ok()?;
    let mut undecoded = None;
    for url in candidates {
        // Without the query, which only holds signatures.
        let name = url.split('?').next().unwrap_or(url);
        let (content_type, body) = match download(&client, url).await {
            Ok(found) => found,
            Err(err) => {
                eprintln!("prism: artwork: {name}: {err:#}");
                continue;
            }
        };
        let letterboxed = art::is_letterboxed(url);
        let decoding = tokio::task::spawn_blocking(move || (art::decode(&body, letterboxed), body));
        let Ok((pictures, body)) = decoding.await else { continue };
        let decoded = pictures.is_some();
        let found = Found { url: url.clone(), content_type, body, pictures };
        if decoded {
            return Some(found);
        }
        eprintln!("prism: artwork: {name}: cannot decode {}", found.content_type);
        undecoded.get_or_insert(found);
    }
    undecoded
}

/// Write the picture to the cache directory, for desktops.
async fn store_art(found: &Found) -> anyhow::Result<std::path::PathBuf> {
    let dir = art_dir().ok_or_else(|| anyhow::anyhow!("no cache directory"))?;
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(art_file_name(&found.url, &found.content_type));
    tokio::fs::write(&path, &found.body).await?;
    Ok(path)
}

/// Remove the artwork files that no cache entry points at.
async fn remove_old_art(keep: Vec<String>) {
    let Some(dir) = art_dir() else { return };
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { return };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let old = entry.file_name().to_string_lossy().starts_with("mpris-art.");
        if old && art_uri(&entry.path()).is_some_and(|uri| !keep.contains(&uri)) {
            drop(tokio::fs::remove_file(entry.path()).await);
        }
    }
}

struct Session {
    id: ViewId,
    /// `None` only for sessions made without a page (tests).
    view: Option<View>,
    origin: Origin,
    state: State,
    /// Higher = played more recently.
    order: u64,
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<ViewId, Session>,
    next: u64,
    art: art::Cache,
    /// A position the desktop has not been told about yet (MPRIS `Seeked`).
    seeked: Option<i64>,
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
        self.apply(view.id, Some(view.clone()), origin, state);
    }

    pub(crate) fn apply(&self, id: ViewId, view: Option<View>, origin: Origin, mut state: State) {
        // From here on `art` is the first place to look, and what the picture is cached under.
        let artwork = art::candidates(&state.art, &state.page);
        state.art = artwork.first().cloned().unwrap_or_default();
        {
            let mut inner = self.lock();
            if state.gone {
                // Only the document that reported the player may take it away again.
                if inner.sessions.get(&id).is_some_and(|p| p.origin.context == origin.context) {
                    inner.sessions.remove(&id);
                }
            } else {
                inner.next += 1;
                let next = inner.next;
                let previous = inner.sessions.get(&id);
                // A second, silent player must not push away the one that plays.
                if previous.is_some_and(|p| p.state.playing && !state.playing && p.origin.context != origin.context) {
                    return;
                }
                let started = state.playing && !previous.is_some_and(|p| p.state.playing);
                let order = if started { next } else { previous.map_or(0, |p| p.order) };
                let key = state.art.clone();
                inner.sessions.insert(id, Session { id, view, origin, state, order });
                if !key.is_empty() {
                    let Inner { sessions, art: cache, .. } = &mut *inner;
                    let in_use: Vec<&str> = sessions.values().map(|s| s.state.art.as_str()).collect();
                    if cache.claim(&key, &in_use) {
                        self.fetch_art(artwork);
                    }
                }
            }
        }
        self.notify();
    }

    /// Fetch and decode the artwork in the background.
    fn fetch_art(&self, candidates: Vec<String>) {
        // Tests that run without the app have nothing to fetch with.
        let Some(services) = crate::services::try_get() else { return };
        services.runtime.spawn(async move {
            let Some(found) = find_art(&candidates).await else { return };
            let Ok(path) = store_art(&found).await.inspect_err(|err| eprintln!("prism: artwork: could not be saved: {err}")) else { return };
            let url = &candidates[0];
            let media = &crate::services::get().media;
            let keep: Vec<String> = {
                let mut inner = media.lock();
                if !inner.art.fill(url, art::Art { uri: art_uri(&path), pictures: found.pictures.map(Arc::new) }) {
                    return;
                }
                inner.art.uris().into_iter().map(String::from).collect()
            };
            remove_old_art(keep).await;
            media.notify();
        });
    }

    /// What has been fetched of the artwork at `url`.
    pub fn art(&self, url: &str) -> art::Art {
        self.lock().art.get(url)
    }

    pub fn forget(&self, view: ViewId) {
        let removed = self.lock().sessions.remove(&view);
        if removed.is_some() {
            self.notify();
        }
    }

    fn notify(&self) {
        self.changed.notify_one();
        crate::app::on_every_window(|app| app.media_changed());
    }

    pub fn is_audible(&self, view: ViewId) -> bool {
        self.lock().sessions.get(&view).is_some_and(|s| s.state.audible)
    }

    /// Most recently started first, playing before paused.
    pub fn list(&self) -> Vec<(ViewId, State)> {
        let inner = self.lock();
        let mut list: Vec<_> = inner.sessions.values().collect();
        list.sort_by_key(|s| (!s.state.playing, std::cmp::Reverse(s.order)));
        list.into_iter().map(|s| (s.id, s.state.clone())).collect()
    }

    fn current(&self) -> Option<(ViewId, State)> {
        self.list().into_iter().next()
    }

    /// The current session with its local artwork.
    fn current_with_art(&self) -> Option<(ViewId, State, Option<String>)> {
        let (view, state) = self.current()?;
        let art = self.art(&state.art).uri;
        Some((view, state, art))
    }

    /// `play`, `pause`, `toggle`, `next`, `previous` or `volume` (to `value`). Seeking is
    /// [`seek`](Self::seek).
    pub fn command(&self, view: ViewId, what: &str, value: f64) {
        let target = self.lock().sessions.get(&view).and_then(|s| Some((s.view.clone()?, s.origin.clone())));
        if let Some((view, origin)) = target {
            cdp::reply(&view, &origin, &json!({ "t": "media", "do": what, "to": value }));
        }
    }

    /// Jump to `seconds`, kept within the track. Ignored for live streams.
    pub fn seek(&self, view: ViewId, seconds: f64) {
        let to = {
            let mut inner = self.lock();
            let Some(session) = inner.sessions.get_mut(&view) else { return };
            let Some(to) = seek_target(seconds, session.state.duration) else { return };
            // Shown at once; the page confirms it with its next report.
            session.state.position = to;
            inner.seeked = Some(micros(to));
            to
        };
        self.command(view, "seek", to);
        self.notify();
    }

    fn command_current(&self, what: &str, seconds: f64) {
        if let Some((view, _)) = self.current() {
            self.command(view, what, seconds);
        }
    }

    /// Offer the player on the session bus for as long as this future runs (Prism's lifetime).
    /// Both names are taken at startup and kept: a player that is idle reports `Stopped`.
    pub async fn serve(&'static self) -> zbus::Result<()> {
        self.serve_as(&format!("org.mpris.MediaPlayer2.prism.instance{}", std::process::id())).await
    }

    /// [`serve`](Self::serve) under a chosen instance name.
    pub(crate) async fn serve_as(&'static self, name: &str) -> zbus::Result<()> {
        let bus = zbus::connection::Builder::session()?
            .serve_at(PATH, Root)?
            .serve_at(PATH, Player(self))?
            .name(name)?
            .build()
            .await?;
        // The plain name is shared by every profile's process: the first one gets it.
        if let Err(err) = bus.request_name(SHARED_NAME).await {
            eprintln!("prism: mpris: {SHARED_NAME} is taken by another Prism ({err}); {name} stays available");
        }
        loop {
            if let Err(err) = self.emit_changes(&bus).await {
                eprintln!("prism: mpris: could not emit PropertiesChanged: {err}");
            }
            self.changed.notified().await;
        }
    }

    /// `PropertiesChanged` on `/org/mpris/MediaPlayer2` for everything a session can change.
    async fn emit_changes(&self, bus: &zbus::Connection) -> zbus::Result<()> {
        let player = bus.object_server().interface::<_, Player>(PATH).await?;
        let (signals, player) = (player.signal_emitter(), player.get().await);
        let seeked = self.lock().seeked.take();
        if let Some(position) = seeked {
            Player::seeked(signals, position).await?;
        }
        player.playback_status_changed(signals).await?;
        player.metadata_changed(signals).await?;
        player.can_play_changed(signals).await?;
        player.can_pause_changed(signals).await?;
        player.can_go_next_changed(signals).await?;
        player.can_go_previous_changed(signals).await?;
        player.can_seek_changed(signals).await?;
        player.volume_changed(signals).await
    }
}

const SHARED_NAME: &str = "org.mpris.MediaPlayer2.prism";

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

fn metadata(view: ViewId, state: &State, local_art: Option<&str>) -> HashMap<String, OwnedValue> {
    let mut out = HashMap::new();
    let mut put = |key: &str, value: Value| {
        if let Ok(value) = value.try_to_owned() {
            out.insert(key.to_string(), value);
        }
    };
    if let Ok(track) = ObjectPath::try_from(track_path(view)) {
        put("mpris:trackid", track.into());
    }
    put("xesam:title", state.title.as_str().into());
    put("xesam:artist", vec![state.artist.clone()].into());
    if !state.album.is_empty() {
        put("xesam:album", state.album.as_str().into());
    }
    // Desktops cannot be trusted to fetch remote pictures: only the local copy is offered.
    if let Some(art) = local_art {
        put("mpris:artUrl", art.into());
    }
    if state.duration > 0.0 {
        put("mpris:length", micros(state.duration).into());
    }
    out
}

fn track_path(view: ViewId) -> String {
    format!("/org/prism/track/{view}")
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
        self.0.command_current("stop", 0.0);
    }
    fn next(&self) {
        self.0.command_current("next", 0.0);
    }
    fn previous(&self) {
        self.0.command_current("previous", 0.0);
    }
    fn seek(&self, offset: i64) {
        if let Some((view, state)) = self.0.current() {
            self.0.seek(view, state.position + offset as f64 / 1e6);
        }
    }
    fn set_position(&self, track: ObjectPath<'_>, position: i64) {
        // The specification: a stale track or a position outside it is ignored.
        if let Some((view, state)) = self.0.current()
            && track.as_str() == track_path(view)
            && (0..=micros(state.duration)).contains(&position)
        {
            self.0.seek(view, position as f64 / 1e6);
        }
    }
    #[zbus(signal)]
    async fn seeked(emitter: &zbus::object_server::SignalEmitter<'_>, position: i64) -> zbus::Result<()>;
    fn open_uri(&self, _uri: String) {}

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        playback_status(self.0.current().as_ref().map(|(_, s)| s))
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        self.0.current_with_art().map(|(view, state, art)| metadata(view, &state, art.as_deref())).unwrap_or_default()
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
        self.0.current().map_or(1.0, |(_, s)| s.volume.clamp(0.0, 1.0))
    }
    #[zbus(property)]
    fn set_volume(&self, volume: f64) {
        if volume.is_finite() {
            self.0.command_current("volume", volume.clamp(0.0, 1.0));
        }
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
        self.0.current().is_some()
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.0.current().is_some()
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

/// The session bus for tests that need a real one; `None` on headless machines, where they skip.
#[cfg(test)]
pub(crate) async fn test_session_bus() -> Option<zbus::Connection> {
    zbus::Connection::session().await.inspect_err(|err| eprintln!("skipped: no D-Bus session bus ({err})")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_has_what_desktops_show() {
        let state = State { title: "Song".into(), artist: "Band".into(), duration: 61.5, ..State::default() };
        let map = metadata(3, &state, None);
        assert_eq!(map["mpris:length"], OwnedValue::from(61_500_000i64));
        assert!(map.contains_key("mpris:trackid") && map.contains_key("xesam:artist"));
        assert!(!map.contains_key("mpris:artUrl"), "empty values are left out");
    }

    #[test]
    fn art_url_is_the_local_file() {
        let state = State { title: "Song".into(), art: "https://i.ytimg.com/vi/x/hq.jpg".into(), ..State::default() };
        let uri = art_uri(std::path::Path::new("/home/me/.cache/prism/mpris-art.0a1b2c.jpg")).unwrap();
        assert_eq!(uri, "file:///home/me/.cache/prism/mpris-art.0a1b2c.jpg");
        let map = metadata(1, &state, Some(&uri));
        assert_eq!(map["mpris:artUrl"], OwnedValue::try_from(Value::from(uri.as_str())).unwrap());
        assert!(!metadata(1, &state, None).contains_key("mpris:artUrl"), "remote pictures are not offered");
    }

    #[test]
    fn art_files_are_named_per_picture() {
        let a = art_file_name("https://x.test/a.jpg", "image/png");
        assert!(a.starts_with("mpris-art.") && a.ends_with(".png"));
        assert_ne!(a, art_file_name("https://x.test/b.jpg", "image/png"));
        assert!(art_file_name("https://x.test/a", "").ends_with(".jpg"));
        assert!(art_file_name("https://x.test/a", "image/webp; charset=x").ends_with(".webp"));
    }

    #[test]
    fn seeking_stays_within_the_track() {
        assert_eq!(seek_target(30.0, 100.0), Some(30.0));
        assert_eq!(seek_target(-5.0, 100.0), Some(0.0));
        assert_eq!(seek_target(500.0, 100.0), Some(100.0));
        assert_eq!(seek_target(10.0, 0.0), None, "no duration: live or unknown");
        assert_eq!(seek_target(10.0, f64::INFINITY), None);
        assert_eq!(seek_target(10.0, f64::NAN), None);
        assert_eq!(seek_target(f64::NAN, 100.0), None);
    }

    #[test]
    fn a_seek_shows_at_once_and_live_streams_ignore_it() {
        let media = Media::default();
        let origin = Origin { session: None, context: 1 };
        media.apply(1, None, origin.clone(), State { duration: 100.0, position: 5.0, ..State::default() });
        media.seek(1, 250.0);
        assert_eq!(media.list()[0].1.position, 100.0);
        media.apply(1, None, origin, State { live: true, position: 5.0, ..State::default() });
        media.seek(1, 50.0);
        assert_eq!(media.list()[0].1.position, 5.0);
    }

    /// A server on this machine: `/avif` is a picture that cannot be decoded, `/png` one that can.
    fn picture_server() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = [0; 2048];
                let read = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                let (status, kind, body) = if request.starts_with("GET /png") {
                    let mut png = std::io::Cursor::new(Vec::new());
                    image::RgbaImage::new(8, 8).write_to(&mut png, image::ImageFormat::Png).unwrap();
                    ("200 OK", "image/png", png.into_inner())
                } else if request.starts_with("GET /avif") {
                    ("200 OK", "image/avif", b"\0\0\0\x1cftypavif".to_vec())
                } else {
                    ("404 Not Found", "text/plain", Vec::new())
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                drop(stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&body)));
            }
        });
        base
    }

    #[tokio::test]
    async fn a_picture_that_cannot_be_used_gives_way_to_the_next() {
        let base = picture_server();
        let urls = |paths: &[&str]| paths.iter().map(|p| format!("{base}/{p}")).collect::<Vec<_>>();
        let found = find_art(&urls(&["missing", "avif", "png"])).await.unwrap();
        assert!(found.url.ends_with("/png") && found.pictures.is_some());
        let found = find_art(&urls(&["avif", "missing"])).await.unwrap();
        assert!(found.url.ends_with("/avif") && found.pictures.is_none(), "still offered to the desktop");
        assert!(find_art(&urls(&["missing"])).await.is_none());
    }

    #[tokio::test]
    #[ignore = "needs the network"]
    async fn decodes_a_real_youtube_thumbnail() {
        let found = find_art(&art::candidates("", "https://www.youtube.com/watch?v=8CEkbJwdWCA")).await.unwrap();
        let pictures = found.pictures.unwrap();
        assert_eq!(found.content_type, "image/jpeg");
        assert_eq!((pictures.thumb.width(), pictures.backdrop.width()), (144, 96));
    }

    #[test]
    fn playback_status_follows_the_session() {
        let playing = State { playing: true, ..State::default() };
        let paused = State::default();
        assert_eq!(playback_status(None), "Stopped");
        assert_eq!(playback_status(Some(&playing)), "Playing");
        assert_eq!(playback_status(Some(&paused)), "Paused");
    }

    #[test]
    fn state_parses_what_the_page_sends() {
        let state: State = serde_json::from_str(r#"{"playing":true,"title":"t","artist":"a","album":"","art":"","position":3.5,"duration":10,"next":true,"previous":false,"audible":true}"#).unwrap();
        assert!(state.playing && state.volume == 1.0 && !state.gone);
    }

    /// Starts the real server on the session bus and reads the player back like a desktop would.
    #[tokio::test(flavor = "multi_thread")]
    async fn serves_player_state_on_the_session_bus() {
        let Some(client) = test_session_bus().await else { return };
        let media: &'static Media = Box::leak(Box::default());
        tokio::spawn(async move {
            if let Err(err) = media.serve().await {
                eprintln!("mpris test server stopped: {err}");
            }
        });
        let name = format!("org.mpris.MediaPlayer2.prism.instance{}", std::process::id());
        let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
        let bus_name: zbus::names::BusName = name.as_str().try_into().unwrap();
        let mut registered = false;
        for _ in 0..50 {
            if dbus.name_has_owner(bus_name.clone()).await.unwrap() {
                registered = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(registered, "{name} was never registered");

        let player = zbus::proxy::Builder::<zbus::Proxy>::new(&client).destination(name.as_str()).unwrap().path(PATH).unwrap().interface("org.mpris.MediaPlayer2.Player").unwrap().cache_properties(zbus::proxy::CacheProperties::No).build().await.unwrap();
        let status: String = player.get_property("PlaybackStatus").await.unwrap();
        assert_eq!(status, "Stopped");

        let state = State { playing: true, title: "Song".into(), artist: "Band".into(), duration: 120.0, next: true, ..State::default() };
        media.apply(7, None, Origin { session: None, context: 1 }, state);

        let props = zbus::fdo::PropertiesProxy::builder(&client).destination(name.as_str()).unwrap().path(PATH).unwrap().build().await.unwrap();
        let mut changes = props.receive_properties_changed().await.unwrap();
        let status: String = player.get_property("PlaybackStatus").await.unwrap();
        assert_eq!(status, "Playing");
        let meta: HashMap<String, OwnedValue> = player.get_property("Metadata").await.unwrap();
        let title: String = meta["xesam:title"].try_to_owned().unwrap().try_into().unwrap();
        assert_eq!(title, "Song");
        assert_eq!(meta["mpris:length"], OwnedValue::from(120_000_000i64));
        assert!(player.get_property::<bool>("CanGoNext").await.unwrap());
        assert!(player.get_property::<bool>("CanSeek").await.unwrap());
        // Already-emitted changes may have raced the subscription; a pause must be announced.
        media.apply(7, None, Origin { session: None, context: 1 }, State { playing: false, title: "Song".into(), ..State::default() });
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(change) = futures_util::StreamExt::next(&mut changes).await {
                let Ok(args) = change.args() else { continue };
                let paused = args.changed_properties().get("PlaybackStatus").is_some_and(|v| v == &Value::from("Paused"));
                if args.interface_name().as_str() == "org.mpris.MediaPlayer2.Player" && paused {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(seen, Ok(true), "PropertiesChanged for PlaybackStatus did not arrive");

        let root = zbus::proxy::Builder::<zbus::Proxy>::new(&client).destination(name.as_str()).unwrap().path(PATH).unwrap().interface("org.mpris.MediaPlayer2").unwrap().cache_properties(zbus::proxy::CacheProperties::No).build().await.unwrap();
        assert_eq!(root.get_property::<String>("Identity").await.unwrap(), "Prism");
    }
}
