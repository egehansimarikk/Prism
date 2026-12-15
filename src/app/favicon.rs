//! Tab icons: the cached icon of an origin, fetching the one a page advertises
//! (see `system::tab_icons`), and keeping the tab's icon state in step.

use std::time::Duration;

use slint::{Rgba8Pixel, SharedPixelBuffer};

use super::{App, on_ui_thread};
use crate::cef_engine::ViewId;
use crate::services;
use crate::storage::db::now;
use crate::system::{favicons, tab_icons};

/// A stored icon is looked up again after this long.
const FRESH_SECS: i64 = 7 * 24 * 3600;
/// Time allowed for one candidate, on top of the client's own timeouts.
const ATTEMPT: Duration = Duration::from_secs(12);

fn image_of(rgba: &[u8]) -> Option<slint::Image> {
    let size = tab_icons::SIZE;
    (rgba.len() == (size * size * 4) as usize).then(|| slint::Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, size, size)))
}

impl App {
    /// The icon kept for the origin of `url`: in memory, else from the database.
    pub(super) fn stored_tab_icon(&self, url: &str) -> Option<slint::Image> {
        let origin = tab_icons::origin_of(url)?;
        if let Some(icon) = self.tab_icons.borrow().get(&origin) {
            return Some(icon.clone());
        }
        let stored = services::db().favicon(&origin).ok().flatten()?;
        let icon = image_of(&stored.rgba)?;
        self.tab_icons.borrow_mut().insert(origin, icon.clone());
        Some(icon)
    }

    /// The page advertised its icons.
    pub(super) fn favicon_urls(&self, view: ViewId, urls: &[String]) {
        let ranked = tab_icons::rank_icon_urls(urls);
        if !ranked.is_empty() {
            self.request_icon(view, ranked);
        }
    }

    /// A page that finished loading without advertising an icon gets `/favicon.ico`.
    pub(super) fn icon_fallback(&self, view: ViewId) {
        let mut candidate = None;
        self.tab_of(view, |t| {
            if t.icon.is_none() && t.icon_url.is_none() {
                candidate = tab_icons::origin_of(&t.url).map(|o| format!("{o}/favicon.ico"));
            }
        });
        if let Some(url) = candidate {
            self.request_icon(view, vec![url]);
        }
    }

    fn request_icon(&self, view: ViewId, candidates: Vec<String>) {
        let mut page = String::new();
        let first = candidates[0].clone();
        self.tab_of(view, |t| {
            page.clone_from(&t.url);
            t.icon_url = Some(first);
            t.icon_pending = t.icon.is_none();
        });
        let Some(origin) = tab_icons::origin_of(&page) else { return };
        let host = services::host_of(&page);
        self.sync_tabs();
        services::get().runtime.spawn(async move {
            let stored = services::db().favicon(&origin).ok().flatten();
            if stored.is_some_and(|s| s.icon_url == candidates[0] && now() - s.fetched_at < FRESH_SECS) {
                on_ui_thread(move |app| app.icon_settled(view, &origin));
                return;
            }
            for url in candidates.iter().take(tab_icons::MAX_ATTEMPTS) {
                let Ok(Ok(rgba)) = tokio::time::timeout(ATTEMPT, tab_icons::fetch(url, &host)).await else { continue };
                if let Err(err) = services::db().put_favicon(&origin, url, &rgba) {
                    eprintln!("prism: cannot store the icon of {origin}: {err}");
                }
                // The New Tab page and bookmarks read the same icon from the file cache.
                if let Some(png) = tab_icons::encode_png(&rgba) {
                    let host = host.clone();
                    drop(tokio::task::spawn_blocking(move || favicons::store(&favicons::cache_dir(), &host, &png)).await);
                }
                on_ui_thread(move |app| app.icon_ready(view, &origin, &rgba));
                return;
            }
            on_ui_thread(move |app| app.icon_settled(view, &origin));
        });
    }

    fn icon_ready(&self, view: ViewId, origin: &str, rgba: &[u8]) {
        let Some(icon) = image_of(rgba) else { return };
        self.tab_icons.borrow_mut().insert(origin.to_string(), icon.clone());
        let mut host = None;
        self.tab_of(view, |t| {
            if tab_icons::origin_of(&t.url).as_deref() == Some(origin) {
                t.icon = Some(icon.clone());
                t.icon_pending = false;
                host = Some(services::host_of(&t.url));
            }
        });
        let Some(host) = host else { return };
        let known = self.icons.borrow_mut().insert(host, Some(icon)).flatten().is_some();
        if !known {
            self.refresh_bookmarks();
        }
        self.sync_tabs();
    }

    /// No (new) icon came: stop showing the globe.
    fn icon_settled(&self, view: ViewId, origin: &str) {
        self.tab_of(view, |t| {
            if tab_icons::origin_of(&t.url).as_deref() == Some(origin) {
                t.icon_pending = false;
            }
        });
        self.sync_tabs();
    }
}
