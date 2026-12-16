//! Installing a site as a desktop app, and the windows such apps run in.

use std::cell::RefCell;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use slint::ComponentHandle;

use super::{App, on_ui_thread, on_view, windows};
use crate::cef_engine::{ViewId, cdp};
use crate::services;
use crate::system::{desktop, favicons, tab_icons};
use crate::ui::{InstallOffer, MenuRow};
use crate::webapps::{self, Icon, Manifest, WebApp};

/// Offered when a site has no icon Prism can use.
const FALLBACK_ICON: &[u8] = include_bytes!("../../assets/icons/prism-256x256.png");
const TIMEOUT: Duration = Duration::from_secs(8);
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

struct Found {
    view: ViewId,
    app: WebApp,
    icon: Icon,
}

/// The offer the dialog is showing.
#[derive(Default)]
pub struct Offer(Option<(ViewId, WebApp, Icon)>);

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

async fn best_icon(candidates: Vec<String>, page_host: String) -> Icon {
    let mut vector = None;
    if let Ok(client) = crate::system::plain_client(TIMEOUT) {
        for url in candidates.iter().take(8) {
            let Some(bytes) = bytes_of(&client, url, &page_host).await else { continue };
            if favicons::sniff(&bytes).is_some_and(|(mime, _)| mime == "image/svg+xml") {
                vector.get_or_insert(bytes);
            } else if let Ok(png) = webapps::launcher_icon(&bytes) {
                return Icon::Png(png);
            }
        }
    }
    vector.map(Icon::Svg).unwrap_or_else(|| Icon::Png(FALLBACK_ICON.to_vec()))
}

fn preview(icon: &Icon) -> Option<slint::Image> {
    match icon {
        Icon::Svg(bytes) => slint::Image::load_from_svg_data(bytes).ok(),
        Icon::Png(bytes) => {
            let rgba = image::load_from_memory(bytes).ok()?.to_rgba8();
            let (w, h) = rgba.dimensions();
            Some(slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), w, h)))
        }
    }
}

impl App {
    /// What the address bar and the menu offer for the page at `url`.
    pub(super) fn can_install(&self, url: &str) -> bool {
        !self.is_app() && (url.starts_with("https://") || url.starts_with("http://")) && installed_for(url).is_none()
    }

    /// Read the site's manifest and icons, then ask.
    pub(super) fn install_app(&self) {
        let Some((view, url, title)) = self.strip.borrow().active_tab().and_then(|t| Some((t.view.clone()?, t.url.clone(), t.label()))) else {
            return;
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return self.toast("Only web pages can be installed as apps.");
        }
        let page = view.clone();
        cdp::call(&view, None, "Page.getAppManifest", json!({}), move |reply| {
            let reply = reply.unwrap_or_default();
            let manifest = webapps::parse_manifest(reply["data"].as_str().unwrap_or_default(), reply["url"].as_str().unwrap_or_default(), &url);
            let id = page.id;
            page.eval_isolated(PAGE_ICONS.into(), move |links| {
                offer(id, url, title, manifest, links);
            });
        });
    }

    fn show_offer(&self, found: Found) {
        if self.modal() || !self.is_shown(found.view) {
            return;
        }
        self.close_popover();
        let shell = self.shell();
        let image = preview(&found.icon);
        shell.set_install_name(found.app.name.as_str().into());
        shell.set_install(InstallOffer {
            visible: true,
            url: found.app.url.as_str().into(),
            has_icon: image.is_some(),
            icon: image.unwrap_or_default(),
        });
        *self.offer.borrow_mut() = Offer(Some((found.view, found.app, found.icon)));
    }

    pub(super) fn install_answer(&self, yes: bool) {
        let name = webapps::clean_name(&self.shell().get_install_name());
        if yes && name.is_empty() {
            return;
        }
        let Some((_, mut app, icon)) = self.offer.borrow_mut().0.take() else { return };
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

/// Put the offer together off the UI thread. Runs on CEF's UI thread.
fn offer(view: ViewId, url: String, title: String, manifest: Manifest, links: Option<Value>) {
    let services = services::get();
    let host = services::host_of(&url);
    let mut candidates = manifest.icons.clone();
    candidates.extend(links.and_then(|v| serde_json::from_value::<Vec<String>>(v).ok()).unwrap_or_default());
    if let Some(origin) = tab_icons::origin_of(&url) {
        candidates.push(format!("{origin}/favicon.ico"));
    }
    let Ok(start) = webapps::app_url(manifest.start_url.as_deref().unwrap_or(&url)) else { return };
    let name = [manifest.name.clone(), webapps::clean_name(&title), host.clone()].into_iter().find(|n| !n.is_empty()).unwrap_or_default();
    let profile = services.profile_id.clone();
    let app = WebApp { id: webapps::app_id(&start, &profile), name, url: start, profile };
    services.runtime.spawn(async move {
        let icon = best_icon(candidates, host).await;
        on_view(view, move |owner| owner.show_offer(Found { view, app, icon }));
    });
}
