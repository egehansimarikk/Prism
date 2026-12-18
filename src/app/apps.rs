//! Installing a site as a desktop app, and the windows such apps run in.

use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::RgbaImage;
use serde_json::{Value, json};
use slint::{ComponentHandle, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinSet};

use super::{App, on_ui_thread, on_view, windows};
use crate::cef_engine::{View, ViewId, cdp};
use crate::services;
use crate::system::{desktop, favicons, tab_icons};
use crate::ui::{InstallOffer, MenuRow};
use crate::webapps::{self, Icon, Manifest, WebApp};

/// Offered when a site has no icon Prism can use.
const FALLBACK_ICON: &[u8] = include_bytes!("../../assets/icons/prism-256x256.png");
/// The page answers DevTools in milliseconds; a page that does not is not waited for.
const PAGE_TIMEOUT: Duration = Duration::from_secs(2);
/// One icon download.
const ICON_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// All icon downloads together. The dialog is open meanwhile, but Install waits for it.
const ICON_DEADLINE: Duration = Duration::from_secs(4);
/// Icon addresses tried, best first, and how many are in flight at once.
const MAX_CANDIDATES: usize = 8;
const PARALLEL_FETCHES: usize = 3;
/// A finished offer is kept for a while: closing the dialog and reopening it is instant.
const CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const CACHE_SIZE: usize = 8;
/// The page's own icon links, largest first.
const PAGE_ICONS: &str = "Array.from(document.querySelectorAll('link[rel~=\"apple-touch-icon\"],link[rel~=\"icon\"]'))\
    .sort((a, b) => (parseInt(b.sizes && b.sizes.value) || (b.rel.includes('apple') ? 180 : 16)) - (parseInt(a.sizes && a.sizes.value) || (a.rel.includes('apple') ? 180 : 16)))\
    .map(l => l.href)";

thread_local! {
    /// What is installed, as the desktop's entries say.
    static INSTALLED: RefCell<Option<Vec<WebApp>>> = const { RefCell::new(None) };
}

fn data_dir() -> Option<std::path::PathBuf> {
    dirs::data_dir()
}

fn installed() -> Vec<WebApp> {
    INSTALLED.with(|i| i.borrow_mut().get_or_insert_with(|| data_dir().map(|d| webapps::list(&d)).unwrap_or_default()).clone())
}

/// The entries changed on disk.
pub fn forget_installed() {
    INSTALLED.with(|i| *i.borrow_mut() = None);
}

fn installed_for(url: &str) -> Option<WebApp> {
    let origin = tab_icons::origin_of(url)?;
    let profile = services::get().profile_id.as_str();
    installed().into_iter().find(|a| a.profile == profile && tab_icons::origin_of(&a.url).as_deref() == Some(&origin))
}

/// The app an `--app` window runs: the installed one, or one made up from the address.
pub fn app_for(url: &str) -> WebApp {
    let profile = services::get().profile_id.clone();
    let id = webapps::app_id(url, &profile);
    let name = installed().into_iter().find(|a| a.id == id).map(|a| a.name);
    WebApp { name: name.unwrap_or_else(|| services::host_of(url)), id, url: url.to_string(), profile }
}

pub fn installed_icon(id: &str) -> Option<slint::Image> {
    let data = data_dir()?;
    webapps::icon_paths(&data, id).iter().find_map(|p| slint::Image::load_from_path(p).ok())
}

/// What the dialog is open on.
struct Open {
    /// Tells this offer's late answers from an older one's.
    token: u64,
    view: ViewId,
    /// The site the offer was made for; the offer ends when the tab leaves it.
    origin: Option<String>,
    app: WebApp,
    /// `None` while the real one is being looked for.
    icon: Option<Icon>,
    /// The name as Prism put it in the field, to tell whether the person has typed since.
    shown_name: String,
    _lookup: Option<StopOnDrop>,
}

/// The offer the dialog is showing. Dropping it ends the lookup behind it.
#[derive(Default)]
pub struct Offer(Option<Open>);

struct StopOnDrop(AbortHandle);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// An offer put together: what the manifest and the icon links gave.
#[derive(Clone)]
struct Prepared {
    app: WebApp,
    icon: Icon,
    /// The icon decoded, so the UI thread only wraps it. `None` for vector icons.
    pixels: Option<SharedPixelBuffer<Rgba8Pixel>>,
    /// The site's own icon, not a stand-in; only these are kept for next time.
    genuine: bool,
}

static PREPARED: Mutex<Vec<(String, Instant, Prepared)>> = Mutex::new(Vec::new());

fn cached(url: &str) -> Option<Prepared> {
    let mut cache = PREPARED.lock().ok()?;
    cache.retain(|(_, at, _)| at.elapsed() < CACHE_TTL);
    cache.iter().find(|(key, ..)| key == url).map(|(.., prepared)| prepared.clone())
}

fn remember(url: &str, prepared: &Prepared) {
    let Ok(mut cache) = PREPARED.lock() else { return };
    cache.retain(|(key, ..)| key != url);
    if cache.len() >= CACHE_SIZE {
        cache.remove(0);
    }
    cache.push((url.to_string(), Instant::now(), prepared.clone()));
}

/// An icon file, decoded off the UI thread.
enum Fetched {
    Raster(RgbaImage),
    Svg(Vec<u8>),
}

async fn bytes_of(client: &reqwest::Client, url: &str, page_host: &str) -> Option<Vec<u8>> {
    if let Some(rest) = url.strip_prefix("data:") {
        let data = rest.split_once(";base64,")?.1;
        return base64::engine::general_purpose::STANDARD.decode(data.trim()).ok();
    }
    let parsed = url::Url::parse(url).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    // A public page must not make Prism probe the local network.
    if host != page_host && !favicons::fetchable_host(&host) {
        return None;
    }
    let mut response = client.get(parsed).send().await.ok()?.error_for_status().ok()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > webapps::MAX_ICON_BYTES {
            return None;
        }
    }
    Some(body)
}

async fn fetch_one(client: reqwest::Client, url: String, page_host: String) -> Option<Fetched> {
    let bytes = bytes_of(&client, &url, &page_host).await?;
    if favicons::sniff(&bytes).is_some_and(|(mime, _)| mime == "image/svg+xml") {
        return Some(Fetched::Svg(bytes));
    }
    // Decoding and resizing a large icon is real work: not on the async workers.
    tokio::task::spawn_blocking(move || webapps::launcher_canvas(&bytes).ok()).await.ok().flatten().map(Fetched::Raster)
}

/// Where the candidates stand: the answer, or whether to keep waiting.
#[derive(Debug, PartialEq)]
enum Verdict {
    Wait,
    /// The best candidate that is a bitmap, once every better one has failed.
    Raster(usize),
    /// Everything answered and nothing was a bitmap.
    Done,
}

/// `results[i]` is `None` while candidate `i` is in flight (or not started),
/// `Some(None)` when it failed. A worse candidate never wins over one still pending.
fn verdict(results: &[Option<Option<Fetched>>]) -> Verdict {
    for (i, result) in results.iter().enumerate() {
        match result {
            None => return Verdict::Wait,
            Some(Some(Fetched::Raster(_))) => return Verdict::Raster(i),
            Some(_) => {}
        }
    }
    Verdict::Done
}

/// The best icon of `candidates`, which keep their order of preference: a bitmap
/// beats a vector, an earlier one beats a later one. A few are fetched at once,
/// so a dead address costs nothing while a good one is on its way.
async fn best_icon(client: &reqwest::Client, candidates: &[String], page_host: &str) -> Option<Fetched> {
    let list = &candidates[..candidates.len().min(MAX_CANDIDATES)];
    let mut results: Vec<Option<Option<Fetched>>> = list.iter().map(|_| None).collect();
    // Dropped with this future: every request still running is cancelled.
    let mut running = JoinSet::new();
    let mut started = 0;
    loop {
        while started < list.len() && running.len() < PARALLEL_FETCHES {
            let (i, client, url, host) = (started, client.clone(), list[started].clone(), page_host.to_string());
            running.spawn(async move { (i, fetch_one(client, url, host).await) });
            started += 1;
        }
        match verdict(&results) {
            Verdict::Raster(i) => return results[i].take().flatten(),
            Verdict::Done => break,
            Verdict::Wait => {}
        }
        match running.join_next().await {
            Some(Ok((i, fetched))) => results[i] = Some(fetched),
            Some(Err(_)) => {}
            None => break,
        }
    }
    results.into_iter().flatten().flatten().find(|f| matches!(f, Fetched::Svg(_)))
}

/// The tab's own icon, stretched to the launcher's size; else Prism's.
fn stand_in(origin: Option<&str>) -> RgbaImage {
    let stored = origin.and_then(|o| services::db().favicon(o).ok().flatten());
    stored
        .and_then(|s| RgbaImage::from_raw(tab_icons::SIZE, tab_icons::SIZE, s.rgba))
        .and_then(|image| webapps::fit_canvas(image).ok())
        .or_else(|| webapps::launcher_canvas(FALLBACK_ICON).ok())
        .unwrap_or_else(|| RgbaImage::new(webapps::ICON_SIZE, webapps::ICON_SIZE))
}

fn raster(canvas: &RgbaImage) -> Option<(Icon, SharedPixelBuffer<Rgba8Pixel>)> {
    let (w, h) = canvas.dimensions();
    Some((Icon::Png(webapps::encode_png(canvas).ok()?), SharedPixelBuffer::clone_from_slice(canvas.as_raw(), w, h)))
}

async fn answer<T>(rx: oneshot::Receiver<T>) -> Option<T> {
    tokio::time::timeout(PAGE_TIMEOUT, rx).await.ok()?.ok()
}

/// Put the offer together: the page's manifest and icon links (asked at once),
/// then the icon. Never touches the UI thread.
async fn prepare(view: View, url: String, title: String, provisional: WebApp) -> Prepared {
    let (manifest_tx, manifest_rx) = oneshot::channel();
    let (links_tx, links_rx) = oneshot::channel();
    cdp::call(&view, None, "Page.getAppManifest", json!({}), move |reply| drop(manifest_tx.send(reply.ok())));
    view.eval_isolated(PAGE_ICONS.into(), move |links| drop(links_tx.send(links)));
    let (reply, links) = tokio::join!(answer(manifest_rx), answer(links_rx));
    let reply = reply.flatten().unwrap_or_default();
    let manifest = webapps::parse_manifest(reply["data"].as_str().unwrap_or_default(), reply["url"].as_str().unwrap_or_default(), &url);
    build(&url, &title, manifest, links.flatten(), provisional).await
}

async fn build(url: &str, title: &str, manifest: Manifest, links: Option<Value>, provisional: WebApp) -> Prepared {
    let host = services::host_of(url);
    let origin = tab_icons::origin_of(url);
    let mut candidates = manifest.icons.clone();
    candidates.extend(links.and_then(|v| serde_json::from_value::<Vec<String>>(v).ok()).unwrap_or_default());
    candidates.extend(origin.as_ref().map(|o| format!("{o}/favicon.ico")));
    let start = manifest.start_url.as_deref().and_then(|s| webapps::app_url(s).ok()).unwrap_or(provisional.url);
    let name = [manifest.name, webapps::clean_name(title), host.clone()].into_iter().find(|n| !n.is_empty()).unwrap_or_default();
    let app = WebApp { id: webapps::app_id(&start, &provisional.profile), name, url: start, profile: provisional.profile };

    let found = match crate::system::plain_client(ICON_REQUEST_TIMEOUT) {
        Ok(client) => tokio::time::timeout(ICON_DEADLINE, best_icon(&client, &candidates, &host)).await.ok().flatten(),
        Err(_) => None,
    };
    match found {
        Some(Fetched::Raster(canvas)) => {
            let made = tokio::task::spawn_blocking(move || raster(&canvas)).await.ok().flatten();
            if let Some((icon, pixels)) = made {
                return Prepared { app, icon, pixels: Some(pixels), genuine: true };
            }
        }
        Some(Fetched::Svg(bytes)) => return Prepared { app, icon: Icon::Svg(bytes), pixels: None, genuine: true },
        None => {}
    }
    // Nothing usable came: what the dialog already shows is what gets installed.
    let made = tokio::task::spawn_blocking(move || raster(&stand_in(origin.as_deref()))).await.ok().flatten();
    match made {
        Some((icon, pixels)) => Prepared { app, icon, pixels: Some(pixels), genuine: false },
        None => Prepared { app, icon: Icon::Png(FALLBACK_ICON.to_vec()), pixels: None, genuine: false },
    }
}

fn image_of(prepared: &Prepared) -> Option<slint::Image> {
    match (&prepared.pixels, &prepared.icon) {
        (Some(pixels), _) => Some(slint::Image::from_rgba8(pixels.clone())),
        (None, Icon::Svg(bytes)) => slint::Image::load_from_svg_data(bytes).ok(),
        (None, Icon::Png(_)) => None,
    }
}

impl App {
    /// What the address bar and the menu offer for the page at `url`.
    pub(super) fn can_install(&self, url: &str) -> bool {
        !self.is_app() && (url.starts_with("https://") || url.starts_with("http://")) && installed_for(url).is_none()
    }

    /// Ask at once, from what the tab knows; the site's manifest and icon follow.
    pub(super) fn install_app(&self) {
        if self.modal() {
            return;
        }
        let Some((view, url, title, icon)) =
            self.strip.borrow().active_tab().and_then(|t| Some((t.view.clone()?, t.url.clone(), t.label(), t.icon.clone())))
        else {
            return;
        };
        let Ok(start) = webapps::app_url(&url) else {
            return self.toast("Only web pages can be installed as apps.");
        };
        let profile = self.services.profile_id.clone();
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        if let Some(ready) = cached(&url) {
            let image = image_of(&ready);
            return self.show_offer(Open { token, view: view.id, origin: tab_icons::origin_of(&url), app: ready.app.clone(), icon: Some(ready.icon.clone()), shown_name: String::new(), _lookup: None }, image, false);
        }
        let name = [webapps::clean_name(&title), services::host_of(&url)].into_iter().find(|n| !n.is_empty()).unwrap_or_default();
        let provisional = WebApp { id: webapps::app_id(&start, &profile), name, url: start, profile };
        let (id, key, origin) = (view.id, url.clone(), tab_icons::origin_of(&url));
        let task = self.services.runtime.spawn({
            let provisional = provisional.clone();
            async move {
                let prepared = prepare(view, url, title, provisional).await;
                if prepared.genuine {
                    remember(&key, &prepared);
                }
                on_view(id, move |owner| owner.offer_ready(token, prepared));
            }
        });
        let open = Open { token, view: id, origin, app: provisional, icon: None, shown_name: String::new(), _lookup: Some(StopOnDrop(task.abort_handle())) };
        self.show_offer(open, icon, true);
    }

    fn show_offer(&self, mut open: Open, image: Option<slint::Image>, loading: bool) {
        self.close_popover();
        let shell = self.shell();
        open.shown_name = open.app.name.clone();
        shell.set_install_name(open.app.name.as_str().into());
        shell.set_install(InstallOffer {
            visible: true,
            loading,
            url: open.app.url.as_str().into(),
            has_icon: image.is_some(),
            icon: image.unwrap_or_default(),
        });
        *self.offer.borrow_mut() = Offer(Some(open));
    }

    /// The manifest and the icon arrived for the offer `token`; fill them in.
    fn offer_ready(&self, token: u64, prepared: Prepared) {
        let view = {
            let offer = self.offer.borrow();
            match offer.0.as_ref() {
                Some(open) if open.token == token => open.view,
                _ => return,
            }
        };
        // The page went elsewhere (or away) while the icon was coming.
        let mut now = None;
        if self.tab_of(view, |t| now = tab_icons::origin_of(&t.url)).is_none() {
            return self.cancel_offer(view);
        }
        let shell = self.shell();
        let typed = shell.get_install_name();
        let name = {
            let mut offer = self.offer.borrow_mut();
            let Some(open) = offer.0.as_mut().filter(|o| o.token == token) else { return };
            if now != open.origin {
                drop(offer);
                return self.cancel_offer(view);
            }
            // Whatever the person has typed since the dialog opened stays.
            let edited = typed.as_str() != open.shown_name;
            let mut app = prepared.app.clone();
            if edited {
                app.name = webapps::clean_name(&typed);
            }
            open.shown_name = app.name.clone();
            open.app = app;
            open.icon = Some(prepared.icon.clone());
            open.app.name.clone()
        };
        let mut state = shell.get_install();
        if let Some(image) = image_of(&prepared) {
            state.icon = image;
            state.has_icon = true;
        }
        state.url = prepared.app.url.as_str().into();
        state.loading = false;
        shell.set_install_name(name.as_str().into());
        shell.set_install(state);
    }

    /// The offer for `view` is over: its page left or closed. Not an answer.
    pub(super) fn cancel_offer(&self, view: ViewId) {
        if !self.offer.borrow().0.as_ref().is_some_and(|o| o.view == view) {
            return;
        }
        let open = self.offer.borrow_mut().0.take();
        drop(open);
        self.shell().set_install(InstallOffer::default());
        self.ui.invoke_focus_page();
    }

    pub(super) fn install_answer(&self, yes: bool) {
        let name = webapps::clean_name(&self.shell().get_install_name());
        // Still looking for the icon: Install is greyed out, and Enter must not slip past it.
        if yes && (name.is_empty() || self.shell().get_install().loading) {
            return;
        }
        let Some(Open { mut app, icon, .. }) = self.offer.borrow_mut().0.take() else { return };
        let icon = icon.unwrap_or_else(|| Icon::Png(FALLBACK_ICON.to_vec()));
        self.shell().set_install(InstallOffer::default());
        self.ui.invoke_focus_page();
        if !yes {
            return;
        }
        app.name = name;
        let window = self.id;
        self.services.runtime.spawn_blocking(move || {
            let result = data_dir()
                .ok_or_else(|| anyhow::anyhow!("there is no data folder"))
                .and_then(|data| {
                    webapps::install(&data, &desktop::launcher_path()?, &app, &icon)?;
                    desktop::refresh_caches(&data);
                    Ok(())
                });
            windows::on_window(window, move |owner| {
                forget_installed();
                match result {
                    Ok(()) => {
                        let (message, url) = (format!("{} is installed.", app.name), app.url.clone());
                        owner.toast_with(&message, "Open", move |_| super::open_app_window(&url));
                    }
                    Err(err) => owner.error(&format!("The app was not installed: {err:#}")),
                }
                owner.sync_page();
            });
        });
    }

    /// The menu of an app window.
    pub(super) fn app_menu(&self) -> Vec<MenuRow> {
        let i = self.icons_global();
        let row = |id: &str, text: &str, icon: slint::SharedString, trailing: &str| MenuRow {
            id: id.into(),
            text: text.into(),
            icon,
            trailing: trailing.into(),
            enabled: true,
            ..Default::default()
        };
        vec![
            row("open-in-browser", "Open in Prism", i.get_open_external(), ""),
            row("copy-url", "Copy page address", i.get_copy(), ""),
            MenuRow { separator: true, ..Default::default() },
            row("find", "Find in page", i.get_search(), "Ctrl+F"),
            row("print", "Print or save as PDF", i.get_save(), "Ctrl+P"),
            row("devtools", "Developer tools", i.get_code(), "F12"),
            MenuRow { separator: true, ..Default::default() },
            row("open-downloads", "Downloads", i.get_download(), "Ctrl+J"),
            row("manage-apps", "Manage apps", i.get_tune(), ""),
            row("quit", "Close window", i.get_close(), "Ctrl+W"),
        ]
    }

    pub(super) fn open_in_browser(&self) {
        let url = self.strip.borrow().active_tab().map(|t| t.url.clone());
        if let Some(url) = url {
            on_ui_thread(move |_| {
                super::in_browser(|browser| browser.open_tab(&url, true));
            });
        }
    }

    pub(super) fn icons_global(&self) -> crate::ui::Icons<'_> {
        self.ui.global::<crate::ui::Icons>()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn png() -> Vec<u8> {
        let mut out = Vec::new();
        RgbaImage::from_pixel(64, 32, image::Rgba([9, 8, 7, 255])).write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
        out
    }

    /// A site on 127.0.0.1: `/ok.png`, `/i.svg`, `/hang` (never answers); anything else is a 404.
    /// Every answer takes `delay`.
    async fn site(delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut request = [0u8; 2048];
                    let n = socket.read(&mut request).await.unwrap_or(0);
                    let path = String::from_utf8_lossy(&request[..n]).split_whitespace().nth(1).unwrap_or("/").to_string();
                    if path == "/hang" {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return;
                    }
                    tokio::time::sleep(delay).await;
                    let (status, body) = match path.as_str() {
                        "/ok.png" => ("200 OK", png()),
                        "/i.svg" => ("200 OK", b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec()),
                        _ => ("404 Not Found", Vec::new()),
                    };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    drop(socket.write_all(head.as_bytes()).await);
                    drop(socket.write_all(&body).await);
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    fn urls(base: &str, paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| format!("{base}{p}")).collect()
    }

    fn ready() -> Option<Option<Fetched>> {
        Some(Some(Fetched::Raster(RgbaImage::new(1, 1))))
    }

    #[test]
    fn a_better_candidate_still_in_flight_is_waited_for() {
        assert_eq!(verdict(&[None, ready()]), Verdict::Wait);
        assert_eq!(verdict(&[Some(None), ready(), None]), Verdict::Raster(1));
        assert_eq!(verdict(&[Some(None), Some(Some(Fetched::Svg(Vec::new())))]), Verdict::Done);
        assert_eq!(verdict(&[]), Verdict::Done);
    }

    #[tokio::test]
    async fn dead_addresses_are_tried_together_not_one_after_another() {
        let base = site(Duration::from_millis(300)).await;
        let client = crate::system::plain_client(Duration::from_secs(3)).unwrap();
        let candidates = urls(&base, &["/gone-1", "/gone-2", "/ok.png"]);

        // What the dialog used to do: one at a time.
        let started = Instant::now();
        let mut found = None;
        for url in &candidates {
            if let Some(bytes) = bytes_of(&client, url, "127.0.0.1").await {
                found = Some(bytes);
                break;
            }
        }
        let one_by_one = started.elapsed();
        assert!(found.is_some());

        let started = Instant::now();
        let icon = best_icon(&client, &candidates, "127.0.0.1").await;
        let together = started.elapsed();
        eprintln!("one by one: {one_by_one:?}, together: {together:?}");
        assert!(matches!(icon, Some(Fetched::Raster(c)) if c.dimensions() == (256, 256)));
        assert!(together < one_by_one * 2 / 3, "{together:?} against {one_by_one:?}");
    }

    #[tokio::test]
    async fn an_address_that_never_answers_is_given_up_on() {
        let base = site(Duration::ZERO).await;
        let client = crate::system::plain_client(Duration::from_millis(300)).unwrap();
        let started = Instant::now();
        let icon = best_icon(&client, &urls(&base, &["/hang", "/ok.png"]), "127.0.0.1").await;
        assert!(matches!(icon, Some(Fetched::Raster(_))));
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());

        // The whole lookup is bounded too, and stops its requests when dropped.
        let started = Instant::now();
        let hang = urls(&base, &["/hang"]);
        let slow = best_icon(&client, &hang, "127.0.0.1");
        assert!(tokio::time::timeout(Duration::from_millis(100), slow).await.is_err());
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn a_vector_icon_is_only_used_when_there_is_no_bitmap() {
        let base = site(Duration::ZERO).await;
        let client = crate::system::plain_client(Duration::from_secs(3)).unwrap();
        let both = best_icon(&client, &urls(&base, &["/i.svg", "/ok.png"]), "127.0.0.1").await;
        assert!(matches!(both, Some(Fetched::Raster(_))));
        let only = best_icon(&client, &urls(&base, &["/gone", "/i.svg"]), "127.0.0.1").await;
        assert!(matches!(only, Some(Fetched::Svg(_))));
        assert!(best_icon(&client, &urls(&base, &["/gone"]), "127.0.0.1").await.is_none());
        assert!(best_icon(&client, &[], "127.0.0.1").await.is_none());
    }

    #[test]
    fn a_finished_offer_is_reused_for_the_same_page_only() {
        let prepared = |genuine| Prepared {
            app: WebApp { id: "prism-app-x-1".into(), name: "X".into(), url: "https://x.test/".into(), profile: "default".into() },
            icon: Icon::Svg(Vec::new()),
            pixels: None,
            genuine,
        };
        assert!(cached("https://cache-test.example/a").is_none());
        remember("https://cache-test.example/a", &prepared(true));
        assert_eq!(cached("https://cache-test.example/a").map(|p| p.app.name), Some("X".to_string()));
        assert!(cached("https://cache-test.example/b").is_none());
        for i in 0..=CACHE_SIZE {
            remember(&format!("https://cache-test.example/fill-{i}"), &prepared(true));
        }
        assert!(PREPARED.lock().unwrap().len() <= CACHE_SIZE);
    }
}
