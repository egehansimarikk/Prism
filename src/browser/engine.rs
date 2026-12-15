//! WebKitGTK tab lifecycle via `wry`.
//!
//! # How the engine shares the window with Slint
//!
//! Slint draws the chrome into its own winit window; each tab is a WebKitGTK
//! view attached with [`WebViewBuilder::build_as_child`] as a native X11 child
//! surface, positioned by [`Engine::layout`] to the rectangle under the
//! toolbar. The two toolkits keep separate render pipelines. GTK's main loop is
//! advanced from a Slint timer (see `app/mod.rs`), so everything here runs on
//! the UI thread and nothing in this module is `Send`.
//!
//! wry's child-webview support on Linux needs an X11 parent, so on Wayland
//! sessions `main.rs` routes both toolkits through XWayland before either one
//! initialises.
//!
//! Native child surfaces always stack above Slint's drawing, so
//! [`Engine::layout`] unmaps the active view while a full-page overlay
//! (Settings, Library) covers it and remaps it when the overlay closes.
//! Floating popovers do not unmap it: they live in their own window above the
//! page (see `app/popover.rs`). For overlays only the X container window is unmapped:
//! GTK still considers the view visible, so WebKit keeps its rendered layers
//! and the remap is a plain expose instead of a full re-render. Tab switches
//! use wry's `set_visible`, which also hides the view at the GTK level so
//! background tabs are throttled.
//!
//! Userscripts and user styles ([`super::extensions`]) are added to each
//! tab's own `UserContentManager` next to wry's init scripts and are swapped
//! in place by [`Engine::sync_user_content`] when they change.
//!
//! wry callbacks never touch [`Engine`] directly (that would re-enter a
//! `RefCell` borrow while e.g. `load_url` runs). They push [`EngineEvent`]s
//! onto a shared queue that the UI loop drains each frame.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_ulong;
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::{Context, Result, anyhow};
use gtk::glib::{self, prelude::ObjectExt};
use webkit2gtk::{
    HardwareAccelerationPolicy, NotificationPermissionRequest, PermissionRequest, SettingsExt, WebContextExt, WebViewExt,
    WebsiteDataManagerExt, WebsiteDataManagerExtManual, WebsiteDataTypes,
};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::raw_window_handle::HasWindowHandle;
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder, WebViewExtUnix};

use super::downloads::{Decision, SharedPolicy};
use super::extensions::{AttachedContent, GmReply, UserContent};
use super::hybrid_router::{DETECTOR_SCRIPT, DetectorMessage, HandoffReason, RouteRules};
use super::scripts::{self, NewTabLook};
use crate::config::{NewTabTheme, clamp_dim};

#[derive(Debug, Clone)]
pub enum EngineEvent {
    TitleChanged { tab: i32, title: String },
    LoadStarted { tab: i32, url: String },
    LoadFinished { tab: i32, url: String },
    /// The router or the injected detector wants this page in the container.
    Handoff { tab: i32, url: String, reason: HandoffReason },
    /// "Ask" mode: a routed site loaded in Prism; offer the container.
    HandoffSuggested { tab: i32, url: String, rule: String },
    /// A routed site was opened but no Chromium runtime is installed.
    HandoffUnavailable { rule: String },
    /// HTTPS-only mode refused a plain-HTTP navigation.
    InsecureBlocked { tab: i32, url: String },
    Blocked { url: String },
    OpenInNewTab { url: String },
    /// A keyboard shortcut pressed while the webview had focus.
    Shortcut { action: String },
    FindResult { tab: i32, current: i32, total: i32 },
    /// WebKit created a download (used for live progress and cancellation).
    WebkitDownload(webkit2gtk::Download),
    DownloadStarted { url: String, path: PathBuf },
    /// "Ask where to save": the request was cancelled; show a save dialog.
    DownloadAsk { url: String, filename: String },
    DownloadFinished { url: String, path: Option<PathBuf>, success: bool },
    NotificationRequest { tab: i32, origin: String, request: PermissionRequest },
    /// A mouse button went down in a page: closes floating popovers and
    /// takes focus away from the omnibox. Reported by GTK and by the injected
    /// script, so it may arrive twice per click; handlers are idempotent.
    PagePointerDown,
    /// The New Tab page's customization panel was used.
    NewTab { tab: i32, action: NewTabAction },
    /// A userscript in its own script world sent a GM request (`ext_id` is
    /// known from the world-scoped handler it arrived on, so it is not forgeable).
    Extension { tab: i32, ext_id: i64, body: String, reply: GmReply },
    /// A `*.user.js` / `*.user.css` link was opened: offer to install it.
    InstallRequest { url: String },
}

/// A request from the New Tab page's customization panel.
#[derive(Debug, Clone, PartialEq)]
pub enum NewTabAction {
    Theme(NewTabTheme),
    Dim(f32),
    ChooseWallpaper,
    ResetWallpaper,
    /// Rows of shortcut tiles (1 or 2).
    Rows(u8),
    /// The weather card was switched or its city changed.
    Weather { enabled: bool, city: String },
    /// "Add shortcut": the app picks the free slot.
    AddShortcut { url: String, title: String },
    /// Pin `url` in `slot` (also what editing a tile does).
    Pin { slot: usize, url: String, title: String },
    Unpin { slot: usize },
    /// Remove the tile in `slot`: unpin it and stop suggesting its site.
    Remove { slot: usize, url: String },
}

/// Bounds on what the New Tab page may send (it is untrusted input to Rust).
const MAX_SHORTCUT_URL: usize = 2048;
const MAX_SHORTCUT_TITLE: usize = 200;

pub type EventQueue = Rc<RefCell<VecDeque<EngineEvent>>>;

/// Settings read when a webview is created (and re-applied by [`Engine::apply_options`]).
#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub hardware_acceleration: bool,
    pub user_agent: Option<String>,
    pub do_not_track: bool,
    pub default_zoom: f64,
    pub search_template: String,
    pub data_dir: PathBuf,
}

/// Toggles consulted live from navigation callbacks.
#[derive(Debug, Default)]
pub struct EngineFlags {
    pub adblock: Cell<bool>,
    pub https_only: Cell<bool>,
    pub runtime_available: Cell<bool>,
    pub prompt_handoff: Cell<bool>,
    /// Turn `*.user.js` / `*.user.css` navigations into install requests.
    pub intercept_user_content: Cell<bool>,
    /// The built-in filter list is compiled: new tabs skip the JS fallback filter.
    pub compiled_filters: Cell<bool>,
    /// Sites where the user paused blocking (filter lists are not attached).
    pub paused_hosts: RefCell<Vec<String>>,
}

impl EngineFlags {
    /// Is blocking paused for the page at `url` (its host or a parent domain)?
    pub fn filters_paused_for(&self, url: &str) -> bool {
        let Some(host) = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)) else { return false };
        let host = host.trim_start_matches("www.");
        self.paused_hosts.borrow().iter().any(|p| host == p || host.ends_with(&format!(".{p}")))
    }
}

pub struct Tab {
    pub id: i32,
    pub title: String,
    pub url: String,
    pub loading: bool,
    pub zoom: f64,
    webview: WebView,
    /// The X11 container window wry created for this view (child of the Slint window).
    xid: Option<c_ulong>,
    /// Userscripts and styles added to this tab's content manager.
    attached: Option<AttachedContent>,
}

/// Physical-pixel rectangle the active webview occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Apply bounds and make GTK re-layout and repaint the WebKit widget. The
/// reparented GTK window has no frame clock of its own: without the explicit
/// `queue_resize` + `queue_draw` the view shows stale content, and with
/// hardware acceleration off WebKit never paints at all. Only called on map
/// transitions and viewport changes, never per frame.
fn place(webview: &WebView, viewport: Viewport) {
    use gtk::prelude::WidgetExt;
    let _ = webview.set_bounds(viewport.rect());
    let view = webview.webview();
    view.queue_resize();
    view.queue_draw();
}

/// One step of the visibility state machine computed by [`transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// wry `set_visible(false)`: GTK hide + X unmap (tab no longer shown).
    Hide(i32),
    /// Place, then wry `set_visible(true)`: GTK show + X map.
    Show(i32),
    /// X-unmap only (an overlay covers the view; WebKit keeps its layers).
    Unmap(i32),
    /// Place, then X-map only (the overlay closed).
    Map(i32),
}

/// Visibility state: `shown` is the tab that is visible at the GTK level,
/// `covered` says its X container is unmapped because an overlay is open.
/// An open overlay always wins: while it is open nothing is mapped, and a tab
/// that becomes active meanwhile is not shown until the overlay closes, so at
/// most one container is ever mapped.
fn transition(shown: Option<i32>, covered: bool, active: Option<i32>, overlay: bool) -> (Vec<Op>, Option<i32>, bool) {
    let mut ops = Vec::new();
    if shown != active {
        if let Some(old) = shown {
            ops.push(Op::Hide(old));
        }
        return match active {
            Some(new) if !overlay => {
                ops.push(Op::Show(new));
                (ops, Some(new), false)
            }
            _ => (ops, None, false),
        };
    }
    match shown {
        Some(id) if overlay && !covered => {
            ops.push(Op::Unmap(id));
            (ops, shown, true)
        }
        Some(id) if !overlay && covered => {
            ops.push(Op::Map(id));
            (ops, shown, false)
        }
        _ => (ops, shown, covered),
    }
}

/// Raw Xlib access on GDK's display connection (the one wry created the
/// container windows on). `None` when libX11 cannot be loaded.
struct X11 {
    xlib: x11_dl::xlib::Xlib,
    display: *mut x11_dl::xlib::Display,
}

impl X11 {
    fn open() -> Option<Self> {
        let xlib = x11_dl::xlib::Xlib::open().ok()?;
        // SAFETY: GTK is initialised (Engine::new requires it); this only reads GDK's display.
        let display = unsafe { gdk_x11_sys::gdk_x11_get_default_xdisplay() } as *mut x11_dl::xlib::Display;
        (!display.is_null()).then_some(Self { xlib, display })
    }

    fn set_mapped(&self, xid: c_ulong, mapped: bool) {
        // SAFETY: valid display; X errors on a destroyed window are swallowed by x11_errors.
        unsafe {
            if mapped {
                (self.xlib.XMapWindow)(self.display, xid);
            } else {
                (self.xlib.XUnmapWindow)(self.display, xid);
            }
            (self.xlib.XFlush)(self.display);
        }
    }

    /// No background: the X server then never clears the container to black
    /// on map/expose before WebKit has drawn.
    fn clear_background(&self, xid: c_ulong) {
        // SAFETY: valid display and window; 0 is `None`.
        unsafe {
            (self.xlib.XSetWindowBackgroundPixmap)(self.display, xid, 0);
        }
    }

    /// Put `xid` on top of its siblings (used for the override-redirect popover window).
    fn raise(&self, xid: c_ulong) {
        // SAFETY: valid display; X errors on a destroyed window are swallowed by x11_errors.
        unsafe {
            (self.xlib.XRaiseWindow)(self.display, xid);
            (self.xlib.XFlush)(self.display);
        }
    }

    /// Does a compositing manager own `_NET_WM_CM_S<screen>`? Without one,
    /// transparent pixels of ARGB windows show up black.
    fn compositing_active(&self) -> bool {
        // SAFETY: plain Xlib queries on a valid display; the atom name is NUL-terminated.
        unsafe {
            let screen = (self.xlib.XDefaultScreen)(self.display);
            let Ok(name) = std::ffi::CString::new(format!("_NET_WM_CM_S{screen}")) else { return false };
            let atom = (self.xlib.XInternAtom)(self.display, name.as_ptr(), x11_dl::xlib::False);
            (self.xlib.XGetSelectionOwner)(self.display, atom) != 0
        }
    }

    /// Is the X input focus on `ancestor` or one of its descendants?
    fn focus_within(&self, ancestor: c_ulong) -> bool {
        // SAFETY: plain Xlib queries on a valid display; out-params are initialised by Xlib.
        unsafe {
            let mut focus: c_ulong = 0;
            let mut revert = 0;
            (self.xlib.XGetInputFocus)(self.display, &mut focus, &mut revert);
            let mut window = focus;
            // `PointerRoot` (1) and `None` (0) are not real windows.
            while window > 1 {
                if window == ancestor {
                    return true;
                }
                let (mut root, mut parent) = (0, 0);
                let mut children = std::ptr::null_mut();
                let mut count = 0;
                if (self.xlib.XQueryTree)(self.display, window, &mut root, &mut parent, &mut children, &mut count) == 0 {
                    return false;
                }
                if !children.is_null() {
                    (self.xlib.XFree)(children.cast());
                }
                if parent == root {
                    return false;
                }
                window = parent;
            }
            false
        }
    }

    /// Move X keyboard focus to `xid` (the Slint window), but only if focus
    /// is already somewhere inside it, so another application never loses focus.
    fn focus_window(&self, xid: c_ulong) {
        if !self.focus_within(xid) {
            return;
        }
        // SAFETY: valid display and window.
        unsafe {
            (self.xlib.XSetInputFocus)(self.display, xid, x11_dl::xlib::RevertToParent, x11_dl::xlib::CurrentTime);
            (self.xlib.XFlush)(self.display);
        }
    }
}

/// The X11 window wrapped by the toplevel GtkWindow wry put the view in.
fn container_xid(webview: &WebView) -> Option<c_ulong> {
    use gtk::glib::translate::ToGlibPtr;
    use gtk::prelude::{Cast, WidgetExt};
    let toplevel = webview.webview().toplevel()?.downcast::<gtk::Window>().ok()?;
    let gdk_window = toplevel.window()?;
    let ptr: *mut gtk::gdk::ffi::GdkWindow = gdk_window.to_glib_none().0;
    // SAFETY: `ptr` is a live GdkX11Window (GDK_BACKEND=x11 is enforced in main).
    let xid = unsafe { gdk_x11_sys::gdk_x11_window_get_xid(ptr.cast()) };
    (xid != 0).then_some(xid as c_ulong)
}

impl Viewport {
    fn rect(self) -> Rect {
        Rect {
            position: PhysicalPosition::new(self.x, self.y).into(),
            size: PhysicalSize::new(self.width.max(1), self.height.max(1)).into(),
        }
    }
}

pub struct Engine {
    tabs: Vec<Tab>,
    active: Option<i32>,
    next_id: i32,
    context: WebContext,
    events: EventQueue,
    rules: RouteRules,
    flags: Rc<EngineFlags>,
    downloads: SharedPolicy,
    downloads_registered: bool,
    options: EngineOptions,
    token: Rc<str>,
    /// Signs messages from the New Tab page (a separate, page-visible token).
    newtab_token: Rc<str>,
    newtab_look: NewTabLook,
    /// The New Tab wallpaper as a `data:` URL (the page's origin is
    /// `about:blank`, which may not load `file://` images).
    wallpaper: Option<Rc<str>>,
    /// Shortcut tiles and the weather card, as JSON for the page.
    newtab_sites: Rc<str>,
    newtab_weather: Rc<str>,
    viewport: Option<Viewport>,
    /// Tab whose webview is visible at the GTK level, if any.
    shown: Option<i32>,
    /// `shown`'s X container is unmapped because an overlay is open.
    covered: bool,
    /// The Slint window (parent of every container), for keyboard focus.
    chrome_xid: Option<c_ulong>,
    x11: Option<X11>,
    user_content: UserContent,
}

/// Add the current user content to a tab; GM requests go onto the event queue.
fn attach_user_content(content: &UserContent, events: &EventQueue, tab: i32, webview: &WebView, filters_on: bool) -> Option<AttachedContent> {
    let manager = webview.webview().user_content_manager()?;
    let q = events.clone();
    Some(content.attach(&manager, filters_on, move |ext_id, body, reply| {
        q.borrow_mut().push_back(EngineEvent::Extension { tab, ext_id, body, reply });
    }))
}

/// A link to a userscript or user style (`*.user.js` / `*.user.css`, query ignored).
pub fn is_user_content_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    if !matches!(u.scheme(), "http" | "https" | "file") {
        return false;
    }
    let path = u.path().to_ascii_lowercase();
    path.ends_with(".user.js") || path.ends_with(".user.css")
}

impl Engine {
    /// `gtk::init()` must already have succeeded on this thread.
    pub fn new(
        options: EngineOptions,
        newtab_look: NewTabLook,
        rules: RouteRules,
        flags: Rc<EngineFlags>,
        downloads: SharedPolicy,
        user_content: UserContent,
    ) -> Self {
        let _ = std::fs::create_dir_all(&options.data_dir);
        Self {
            tabs: Vec::new(),
            active: None,
            next_id: 1,
            context: WebContext::new(Some(options.data_dir.clone())),
            events: Rc::new(RefCell::new(VecDeque::new())),
            rules,
            flags,
            downloads,
            downloads_registered: false,
            options,
            token: scripts::session_token().into(),
            newtab_token: scripts::session_token().into(),
            newtab_look,
            wallpaper: None,
            newtab_sites: r#"{"tiles":[],"engine_icon":null}"#.into(),
            newtab_weather: r#"{"state":"off"}"#.into(),
            viewport: None,
            shown: None,
            covered: false,
            chrome_xid: None,
            x11: X11::open(),
            user_content,
        }
    }

    pub fn drain_events(&self) -> Vec<EngineEvent> {
        self.events.borrow_mut().drain(..).collect()
    }

    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub fn active_id(&self) -> Option<i32> {
        self.active
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.active.and_then(|id| self.tab(id))
    }

    pub fn tab(&self, id: i32) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn tab_mut(&mut self, id: i32) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    /// Create a tab attached to `parent` and make it active. `url = None` opens the start page.
    pub fn open_tab<W: HasWindowHandle>(&mut self, parent: &W, url: Option<&str>) -> Result<i32> {
        let id = self.next_id;
        let q = self.events.clone();
        let rules = self.rules.clone();
        let flags = self.flags.clone();
        let token = self.token.clone();
        let newtab_token = self.newtab_token.clone();
        let initial_url = url.map(|u| self.normalize(u)).filter(|u| !u.is_empty());
        let start_html = initial_url.is_none().then(|| self.start_html());
        let user_agent = self.options.user_agent.clone();
        let do_not_track = self.options.do_not_track;
        // With user content, the first page loads only after it is attached,
        // so a document-start script cannot miss the first document.
        let defer_load = initial_url.is_some() && !self.user_content.is_empty();

        let mut builder = WebViewBuilder::new_with_web_context(&mut self.context)
            .with_bounds(self.viewport.unwrap_or(Viewport { x: 0, y: 0, width: 1, height: 1 }).rect())
            .with_visible(false)
            .with_devtools(cfg!(debug_assertions))
            .with_hotkeys_zoom(false)
            .with_initialization_script(DETECTOR_SCRIPT)
            .with_initialization_script(scripts::shortcuts(&token))
            .with_initialization_script_for_main_only(scripts::find(&token), true);
        // The compiled built-in list replaces this script (and blocks more).
        if flags.adblock.get() && !flags.compiled_filters.get() {
            builder = builder.with_initialization_script(content_filter::script());
        }
        if do_not_track {
            builder = builder.with_initialization_script(scripts::DO_NOT_TRACK);
        }
        if let Some(ua) = &user_agent {
            builder = builder.with_user_agent(ua.as_str());
        }

        let nav_q = q.clone();
        let nav_flags = flags.clone();
        builder = builder.with_navigation_handler(move |url: String| {
            if nav_flags.intercept_user_content.get() && is_user_content_url(&url) {
                nav_q.borrow_mut().push_back(EngineEvent::InstallRequest { url });
                return false;
            }
            if nav_flags.adblock.get() && content_filter::is_blocked(&url) {
                nav_q.borrow_mut().push_back(EngineEvent::Blocked { url });
                return false;
            }
            if nav_flags.https_only.get() && is_upgradable_http(&url) {
                nav_q.borrow_mut().push_back(EngineEvent::InsecureBlocked { tab: id, url });
                return false;
            }
            if let Some(rule) = rules.matches(&url) {
                if !nav_flags.runtime_available.get() {
                    nav_q.borrow_mut().push_back(EngineEvent::HandoffUnavailable { rule });
                } else if nav_flags.prompt_handoff.get() {
                    nav_q.borrow_mut().push_back(EngineEvent::HandoffSuggested { tab: id, url, rule });
                } else {
                    nav_q.borrow_mut().push_back(EngineEvent::Handoff { tab: id, url, reason: HandoffReason::Rule(rule) });
                    return false;
                }
            }
            true
        });

        let ipc_q = q.clone();
        builder = builder.with_ipc_handler(move |request: wry::http::Request<String>| {
            if let Some(event) = parse_ipc(id, request.body(), &token, &newtab_token) {
                ipc_q.borrow_mut().push_back(event);
            }
        });

        let title_q = q.clone();
        builder = builder.with_document_title_changed_handler(move |title: String| {
            title_q.borrow_mut().push_back(EngineEvent::TitleChanged { tab: id, title });
        });

        let load_q = q.clone();
        builder = builder.with_on_page_load_handler(move |event: PageLoadEvent, url: String| {
            load_q.borrow_mut().push_back(match event {
                PageLoadEvent::Started => EngineEvent::LoadStarted { tab: id, url },
                PageLoadEvent::Finished => EngineEvent::LoadFinished { tab: id, url },
            });
        });

        let win_q = q.clone();
        builder = builder.with_new_window_req_handler(move |url: String, _features| {
            win_q.borrow_mut().push_back(EngineEvent::OpenInNewTab { url });
            NewWindowResponse::Deny
        });

        // wry registers download handlers on the shared WebKit context, once per
        // webview built with them; registering more than once would handle every
        // download once per tab.
        let register_downloads = !self.downloads_registered;
        if register_downloads {
            let policy = self.downloads.clone();
            let start_q = q.clone();
            builder = builder.with_download_started_handler(move |url: String, path: &mut PathBuf| {
                let decision = policy.borrow_mut().decide(&url, path);
                match decision {
                    Decision::Save(dest) => {
                        *path = dest.clone();
                        start_q.borrow_mut().push_back(EngineEvent::DownloadStarted { url, path: dest });
                        true
                    }
                    Decision::Ask { filename } => {
                        start_q.borrow_mut().push_back(EngineEvent::DownloadAsk { url, filename });
                        false
                    }
                }
            });
            let done_q = q.clone();
            builder = builder.with_download_completed_handler(move |url: String, path: Option<PathBuf>, success: bool| {
                done_q.borrow_mut().push_back(EngineEvent::DownloadFinished { url, path, success });
            });
        }

        builder = match &initial_url {
            Some(_) if defer_load => builder,
            Some(u) => builder.with_url(u.as_str()),
            None => builder.with_html(start_html.unwrap_or_default()),
        };

        let webview = builder
            .build_as_child(parent)
            .map_err(|e| anyhow!("could not attach WebKitGTK view: {e}"))?;
        // Visibility belongs to `layout` alone (an overlay may be open right
        // now); never let a freshly attached child surface map itself.
        let _ = webview.set_visible(false);
        let xid = container_xid(&webview);
        if let (Some(x11), Some(xid)) = (&self.x11, xid) {
            x11.clear_background(xid);
        }
        self.apply_settings(&webview);
        let filters_on = !initial_url.as_deref().is_some_and(|u| self.flags.filters_paused_for(u));
        let attached = attach_user_content(&self.user_content, &self.events, id, &webview, filters_on);
        if let (true, Some(u)) = (defer_load, &initial_url) {
            webview.load_url(u).map_err(|e| anyhow!("load failed: {e}"))?;
        }

        let view = webview.webview();
        if register_downloads {
            self.downloads_registered = true;
            if let Some(ctx) = view.context() {
                let dl_q = q.clone();
                ctx.connect_download_started(move |_, download| {
                    dl_q.borrow_mut().push_back(EngineEvent::WebkitDownload(download.clone()));
                });
            }
        }
        let click_q = q.clone();
        gtk::prelude::WidgetExt::connect_button_press_event(&view, move |_, _| {
            click_q.borrow_mut().push_back(EngineEvent::PagePointerDown);
            glib::Propagation::Proceed
        });
        let perm_q = q;
        view.connect_permission_request(move |view, request| {
            if request.is::<NotificationPermissionRequest>() {
                let origin = view.uri().map(|u| origin_of(&u)).unwrap_or_default();
                perm_q.borrow_mut().push_back(EngineEvent::NotificationRequest { tab: id, origin, request: request.clone() });
                return true; // decided asynchronously from the permission store
            }
            false
        });
        view.set_zoom_level(self.options.default_zoom);

        self.next_id += 1;
        self.tabs.push(Tab {
            id,
            title: String::new(),
            url: initial_url.unwrap_or_default(),
            loading: url.is_some(),
            zoom: self.options.default_zoom,
            webview,
            xid,
            attached,
        });
        self.select(id);
        Ok(id)
    }

    fn apply_settings(&self, webview: &WebView) {
        let view = webview.webview();
        let Some(settings) = WebViewExt::settings(&view) else { return };
        settings.set_hardware_acceleration_policy(if self.options.hardware_acceleration {
            HardwareAccelerationPolicy::Always
        } else {
            HardwareAccelerationPolicy::Never
        });
        // MSE + EME (ClearKey) for adaptive streaming; Widevine is routed to the container.
        settings.set_enable_mediasource(true);
        settings.set_enable_encrypted_media(true);
        settings.set_enable_media_stream(true);
        settings.set_enable_webrtc(true);
        settings.set_enable_smooth_scrolling(true);
        settings.set_enable_back_forward_navigation_gestures(true);
        match &self.options.user_agent {
            Some(ua) => settings.set_user_agent(Some(ua)),
            None => settings.set_user_agent_with_application_details(Some("Prism"), Some(env!("CARGO_PKG_VERSION"))),
        }
    }

    /// Replace the options and re-apply what can change on live webviews
    /// (GPU policy, user agent, default zoom for tabs still at the old default).
    /// Script-level options (DNT, content-filter script) affect tabs opened afterwards.
    pub fn apply_options(&mut self, options: EngineOptions) {
        let old_zoom = self.options.default_zoom;
        self.options = options;
        for tab in &mut self.tabs {
            if (tab.zoom - old_zoom).abs() < 1e-6 {
                tab.zoom = self.options.default_zoom;
                tab.webview.webview().set_zoom_level(tab.zoom);
            }
        }
        for tab in &self.tabs {
            self.apply_settings(&tab.webview);
        }
    }

    /// Close a tab. Returns the id that is now active, if any tab remains.
    pub fn close_tab(&mut self, id: i32) -> Option<i32> {
        let index = self.tabs.iter().position(|t| t.id == id)?;
        let tab = self.tabs.remove(index);
        let _ = tab.webview.set_visible(false);
        if self.shown == Some(id) {
            self.shown = None;
            self.covered = false;
        }
        drop(tab);
        if self.active == Some(id) {
            let next = self.tabs.get(index).or_else(|| self.tabs.last()).map(|t| t.id);
            self.active = None;
            if let Some(next) = next {
                self.select(next);
            }
        }
        self.active
    }

    pub fn select(&mut self, id: i32) {
        if self.tab(id).is_some() {
            self.active = Some(id);
        }
    }

    pub fn normalize(&self, input: &str) -> String {
        normalize_input(input, &self.options.search_template, self.flags.https_only.get())
    }

    /// Navigate the active tab to omnibox input (URL or search terms). Returns the URL.
    pub fn navigate(&mut self, input: &str) -> Result<String> {
        let url = self.normalize(input);
        if url.is_empty() {
            return Ok(url);
        }
        let id = self.active.context("no active tab")?;
        self.load_in_tab(id, &url)?;
        Ok(url)
    }

    pub fn load_in_tab(&mut self, id: i32, url: &str) -> Result<()> {
        let tab = self.tab_mut(id).context("no such tab")?;
        tab.url = url.to_string();
        tab.loading = true;
        tab.webview.load_url(url).map_err(|e| anyhow!("load failed: {e}"))
    }

    fn start_html(&self) -> String {
        scripts::start_page(
            &self.options.search_template,
            &self.newtab_look,
            self.wallpaper.as_deref(),
            &self.newtab_sites,
            &self.newtab_weather,
            &self.newtab_token,
        )
    }

    /// Is tab `id` showing the built-in New Tab page?
    pub fn is_start_page(&self, id: i32) -> bool {
        self.tab(id)
            .is_some_and(|t| t.url.is_empty() && t.webview.url().is_ok_and(|u| u.is_empty() || u.starts_with("about:")))
    }

    /// Restyle the New Tab page (new tabs and every open one).
    pub fn set_newtab_look(&mut self, mut look: NewTabLook) {
        look.dim = clamp_dim(look.dim);
        if look == self.newtab_look {
            return;
        }
        self.newtab_look = look;
        self.run_on_start_pages(&scripts::apply_look_script(&self.newtab_token, &self.newtab_look));
    }

    /// Replace (or with `None` remove) the New Tab wallpaper, live.
    pub fn set_newtab_wallpaper(&mut self, wallpaper: Option<Rc<str>>) {
        // Re-sending a multi-megabyte data URL for an unchanged image is pure cost.
        if self.wallpaper == wallpaper {
            return;
        }
        self.wallpaper = wallpaper;
        self.run_on_start_pages(&scripts::set_wallpaper_script(&self.newtab_token, self.wallpaper.as_deref()));
    }

    /// Replace the shortcut tiles (a JSON array, see `app/newtab/sites.rs`), live.
    pub fn set_newtab_sites(&mut self, json: Rc<str>) {
        if *json == *self.newtab_sites {
            return;
        }
        self.newtab_sites = json;
        self.run_on_start_pages(&scripts::hook_script(&self.newtab_token, "sites", &self.newtab_sites));
    }

    /// Replace the weather card's state (JSON), live.
    pub fn set_newtab_weather(&mut self, json: Rc<str>) {
        if *json == *self.newtab_weather {
            return;
        }
        self.newtab_weather = json;
        self.run_on_start_pages(&scripts::hook_script(&self.newtab_token, "weather", &self.newtab_weather));
    }

    fn run_on_start_pages(&self, script: &str) {
        for tab in self.tabs.iter().filter(|t| self.is_start_page(t.id)) {
            let _ = tab.webview.evaluate_script(script);
        }
    }

    /// Show the built-in start page in the active tab.
    pub fn show_start_page(&mut self) {
        let html = self.start_html();
        if let Some(id) = self.active {
            if let Some(tab) = self.tab_mut(id) {
                tab.url.clear();
                tab.title.clear();
                let _ = tab.webview.load_html(&html);
            }
        }
    }

    pub fn go_back(&self) {
        if let Some(t) = self.active_tab() {
            t.webview.webview().go_back();
        }
    }

    pub fn go_forward(&self) {
        if let Some(t) = self.active_tab() {
            t.webview.webview().go_forward();
        }
    }

    pub fn can_go_back(&self) -> bool {
        self.active_tab().is_some_and(|t| t.webview.webview().can_go_back())
    }

    pub fn can_go_forward(&self) -> bool {
        self.active_tab().is_some_and(|t| t.webview.webview().can_go_forward())
    }

    pub fn reload(&self) {
        if let Some(t) = self.active_tab() {
            let view = t.webview.webview();
            if view.is_loading() {
                view.stop_loading();
            } else {
                view.reload();
            }
        }
    }

    /// Set the active tab's zoom (clamped to 25–500 %). Returns the new level.
    pub fn set_zoom(&mut self, zoom: f64) -> Option<f64> {
        let id = self.active?;
        let tab = self.tab_mut(id)?;
        tab.zoom = zoom.clamp(0.25, 5.0);
        tab.webview.webview().set_zoom_level(tab.zoom);
        Some(tab.zoom)
    }

    /// Find in the active page via the injected `window.find` bridge;
    /// the match counter arrives as [`EngineEvent::FindResult`].
    pub fn find(&self, query: &str, backwards: bool) {
        if let Some(t) = self.active_tab() {
            let q = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into());
            let _ = t.webview.evaluate_script(&format!("window.__prismFind && window.__prismFind({q}, {backwards})"));
        }
    }

    pub fn find_clear(&self) {
        if let Some(t) = self.active_tab() {
            let _ = t.webview.evaluate_script("window.__prismFindClear && window.__prismFindClear()");
        }
    }

    pub fn print(&self) {
        if let Some(t) = self.active_tab() {
            let _ = t.webview.evaluate_script("window.print()");
        }
    }

    /// Let a tab autoplay media without a user gesture.
    pub fn set_autoplay(&self, id: i32, allowed: bool) {
        if let Some(settings) = self.tab(id).and_then(|t| WebViewExt::settings(&t.webview.webview())) {
            settings.set_media_playback_requires_user_gesture(!allowed);
        }
    }

    /// The Slint window that parents the webview containers.
    pub fn set_chrome_window(&mut self, xid: c_ulong) {
        self.chrome_xid = Some(xid);
    }

    /// Raise a top-level X window above its siblings (the popover window).
    pub fn raise_window(&self, xid: c_ulong) {
        if let Some(x11) = &self.x11 {
            x11.raise(xid);
        }
    }

    /// True when a compositing manager blends ARGB windows (assumed when Xlib is unavailable).
    pub fn compositing_active(&self) -> bool {
        self.x11.as_ref().is_none_or(X11::compositing_active)
    }

    /// Move X keyboard focus from a WebKit container back to the Slint window.
    /// (wry's `focus_parent` focuses the container itself, which under KWin
    /// is an unmanaged child and the request is ignored.)
    pub fn focus_chrome(&self) {
        if let (Some(x11), Some(chrome)) = (&self.x11, self.chrome_xid) {
            x11.focus_window(chrome);
        }
    }

    /// Restart a download (after the save dialog picked a destination).
    pub fn download(&self, url: &str) -> bool {
        self.active_tab()
            .or_else(|| self.tabs.first())
            .is_some_and(|t| t.webview.webview().download_uri(url).is_some())
    }

    fn data_manager(&self) -> Option<webkit2gtk::WebsiteDataManager> {
        let tab = self.tabs.first()?;
        tab.webview.webview().context()?.website_data_manager()
    }

    /// Remove cookies, storage and cache for `host` (and its registrable parent).
    pub fn clear_site_data<F>(&self, host: &str, done: F)
    where
        F: FnOnce(Result<usize, String>) + Send + 'static,
    {
        let Some(manager) = self.data_manager() else {
            done(Err("no web context".into()));
            return;
        };
        let host = host.to_ascii_lowercase();
        let m = manager.clone();
        manager.fetch(WebsiteDataTypes::ALL, None::<&gtk::gio::Cancellable>, move |result| match result {
            Err(e) => done(Err(e.to_string())),
            Ok(all) => {
                let matching: Vec<webkit2gtk::WebsiteData> = all
                    .into_iter()
                    .filter(|d| {
                        d.name().is_some_and(|n| {
                            let n = n.to_ascii_lowercase();
                            host == n || host.ends_with(&format!(".{n}")) || n.ends_with(&format!(".{host}"))
                        })
                    })
                    .collect();
                let count = matching.len();
                if count == 0 {
                    done(Ok(0));
                    return;
                }
                let refs: Vec<&webkit2gtk::WebsiteData> = matching.iter().collect();
                m.remove(WebsiteDataTypes::ALL, &refs, None::<&gtk::gio::Cancellable>, move |r| {
                    done(r.map(|_| count).map_err(|e| e.to_string()))
                });
            }
        });
    }

    /// Clear cookies, storage and caches modified within the last `seconds` (0 = all time).
    pub fn clear_all_site_data<F>(&self, seconds: i64, done: F)
    where
        F: FnOnce(Result<(), String>) + Send + 'static,
    {
        let Some(manager) = self.data_manager() else {
            done(Err("no web context".into()));
            return;
        };
        manager.clear(
            WebsiteDataTypes::ALL,
            glib::TimeSpan::from_seconds(seconds.max(0)),
            None::<&gtk::gio::Cancellable>,
            move |r| done(r.map_err(|e| e.to_string())),
        );
    }

    /// Place the active webview over `viewport` and keep it mapped only while
    /// no overlay is open (Slint overlays cannot draw above a native child
    /// surface). Returns true when a container was mapped or unmapped, so the
    /// caller can let GTK paint right away.
    pub fn layout(&mut self, viewport: Viewport, overlay: bool) -> bool {
        let viewport_changed = self.viewport != Some(viewport);
        self.viewport = Some(viewport);

        let (ops, shown, covered) = transition(self.shown, self.covered, self.active, overlay);
        self.shown = shown;
        self.covered = covered;
        for op in &ops {
            match *op {
                Op::Hide(id) => {
                    if let Some(t) = self.tab(id) {
                        let _ = t.webview.set_visible(false);
                    }
                }
                Op::Show(id) => {
                    if let Some(t) = self.tab(id) {
                        // Position first, so the container is never mapped at stale bounds;
                        // again after, because GTK's show may reconfigure its toplevel.
                        place(&t.webview, viewport);
                        let _ = t.webview.set_visible(true);
                        place(&t.webview, viewport);
                    }
                }
                Op::Unmap(id) => self.set_mapped(id, false),
                Op::Map(id) => {
                    if let Some(t) = self.tab(id) {
                        place(&t.webview, viewport);
                    }
                    self.set_mapped(id, true);
                }
            }
        }
        if overlay && !ops.is_empty() {
            // Never leave keyboard focus on a container that is now unmapped.
            self.focus_chrome();
        }
        if ops.is_empty() && viewport_changed && !self.covered {
            if let Some(t) = self.shown.and_then(|id| self.tab(id)) {
                place(&t.webview, viewport);
            }
        }
        !ops.is_empty()
    }

    /// X-level map/unmap of a tab's container; falls back to wry's
    /// `set_visible` when the raw X window is unavailable.
    fn set_mapped(&self, id: i32, mapped: bool) {
        let Some(tab) = self.tab(id) else { return };
        match (&self.x11, tab.xid) {
            (Some(x11), Some(xid)) => x11.set_mapped(xid, mapped),
            _ => {
                let _ = tab.webview.set_visible(mapped);
            }
        }
    }

    /// Give the visible webview keyboard focus (after closing an overlay).
    pub fn focus_page(&self) {
        if self.covered {
            return;
        }
        if let Some(t) = self.shown.and_then(|id| self.tab(id)) {
            let _ = t.webview.focus();
        }
    }

    /// Re-attach user content to every tab whose copy is out of date. Styles
    /// change in open pages at once; scripts run from the next page load.
    pub fn sync_user_content(&mut self) {
        let generation = self.user_content.generation();
        for tab in &mut self.tabs {
            if tab.attached.as_ref().is_some_and(|a| a.generation() == generation) {
                continue;
            }
            let Some(manager) = tab.webview.webview().user_content_manager() else { continue };
            let filters_on = tab.attached.as_ref().is_none_or(AttachedContent::filters_on);
            if let Some(old) = tab.attached.take() {
                old.detach(&manager);
            }
            tab.attached = attach_user_content(&self.user_content, &self.events, tab.id, &tab.webview, filters_on);
        }
    }

    /// Attach or remove the filter lists of tab `id` (blocking paused for its site).
    pub fn set_filters_paused(&mut self, id: i32, paused: bool) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else { return };
        let Some(manager) = tab.webview.webview().user_content_manager() else { return };
        if let Some(attached) = tab.attached.as_mut() {
            attached.set_filters_on(&manager, !paused);
        }
    }

    /// Run `script` in the main frame of tab `id`, in script world `world`
    /// (a userscript's isolated world for its menu commands).
    pub fn run_in_world(&self, id: i32, world: &str, script: &str) {
        let Some(tab) = self.tab(id) else { return };
        tab.webview.webview().evaluate_javascript(script, Some(world), None, None::<&gtk::gio::Cancellable>, |_| {});
    }

    /// Reload tab `id` (e.g. so changed userscripts run).
    pub fn reload_tab(&self, id: i32) {
        if let Some(t) = self.tab(id) {
            t.webview.webview().reload();
        }
    }

    /// Current URL as reported by WebKit (tracks in-page navigations).
    pub fn live_url(&self, id: i32) -> Option<String> {
        self.tab(id).and_then(|t| t.webview.url().ok())
    }
}

/// `slot` of a shortcut message, if it is a valid grid slot.
fn shortcut_slot(v: &serde_json::Value) -> Option<usize> {
    let slot = v.get("slot")?.as_u64()? as usize;
    (slot < crate::storage::topsites_db::MAX_SLOTS).then_some(slot)
}

/// `(url, title)` of a shortcut message: URLs over the limit are refused,
/// titles are cut.
fn shortcut_fields(v: &serde_json::Value) -> Option<(String, String)> {
    let url = v.get("url")?.as_str()?.trim();
    if url.is_empty() || url.len() > MAX_SHORTCUT_URL {
        return None;
    }
    let title = v.get("title").and_then(|t| t.as_str()).unwrap_or("").trim();
    Some((url.to_string(), title.chars().take(MAX_SHORTCUT_TITLE).collect()))
}

fn parse_ipc(tab: i32, body: &str, token: &str, newtab_token: &str) -> Option<EngineEvent> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let kind = v.get("type")?.as_str()?;
    if kind == "prism-handoff" {
        return DetectorMessage::parse(body).map(|(reason, url)| EngineEvent::Handoff { tab, url, reason });
    }
    if kind == "prism-newtab" {
        // Only the start page knows this token (the app also checks the tab).
        if v.get("token").and_then(|t| t.as_str()) != Some(newtab_token) {
            return None;
        }
        let action = match v.get("action")?.as_str()? {
            "theme" => NewTabAction::Theme(NewTabTheme::from_id(v.get("theme")?.as_str()?)?),
            "dim" => NewTabAction::Dim(clamp_dim(v.get("value")?.as_f64()? as f32)),
            "choose-wallpaper" => NewTabAction::ChooseWallpaper,
            "reset-wallpaper" => NewTabAction::ResetWallpaper,
            "rows" => NewTabAction::Rows(match v.get("value")?.as_u64()? {
                n @ 1..=2 => n as u8,
                _ => return None,
            }),
            "weather" => NewTabAction::Weather {
                enabled: v.get("enabled")?.as_bool()?,
                city: v.get("city")?.as_str()?.trim().chars().take(crate::config::NEWTAB_WEATHER_CITY_MAX).collect(),
            },
            "shortcut-add" => {
                let (url, title) = shortcut_fields(&v)?;
                NewTabAction::AddShortcut { url, title }
            }
            "shortcut-pin" => {
                let (url, title) = shortcut_fields(&v)?;
                NewTabAction::Pin { slot: shortcut_slot(&v)?, url, title }
            }
            "shortcut-unpin" => NewTabAction::Unpin { slot: shortcut_slot(&v)? },
            "shortcut-remove" => {
                let url = v.get("url")?.as_str()?;
                if url.len() > MAX_SHORTCUT_URL {
                    return None;
                }
                NewTabAction::Remove { slot: shortcut_slot(&v)?, url: url.to_string() }
            }
            _ => return None,
        };
        return Some(EngineEvent::NewTab { tab, action });
    }
    // Everything else drives browser chrome: require the session token.
    if v.get("token").and_then(|t| t.as_str()) != Some(token) {
        return None;
    }
    match kind {
        "prism-shortcut" => Some(EngineEvent::Shortcut { action: v.get("action")?.as_str()?.to_string() }),
        "prism-find" => Some(EngineEvent::FindResult {
            tab,
            current: v.get("current")?.as_i64()? as i32,
            total: v.get("total")?.as_i64()? as i32,
        }),
        "prism-pointer" => Some(EngineEvent::PagePointerDown),
        _ => None,
    }
}

/// `scheme://host[:port]` for permission storage.
pub fn origin_of(url: &str) -> String {
    url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
}

/// Plain-HTTP URLs that HTTPS-only mode should upgrade (local hosts are exempt).
fn is_upgradable_http(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    if u.scheme() != "http" {
        return false;
    }
    match u.host() {
        Some(url::Host::Domain(d)) => !(d == "localhost" || d.ends_with(".localhost") || d.ends_with(".local")),
        Some(url::Host::Ipv4(ip)) => !(ip.is_loopback() || ip.is_private() || ip.is_link_local()),
        Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
        None => false,
    }
}

pub fn https_upgrade(url: &str) -> Option<String> {
    let mut u = url::Url::parse(url).ok()?;
    u.set_scheme("https").ok()?;
    Some(u.to_string())
}

/// Turn omnibox text into a URL: explicit schemes pass through, things that
/// look like hosts get `https://` (or `http://` for local hosts), everything
/// else becomes a search with `search_template` (`%s` = encoded query).
pub fn normalize_input(input: &str, search_template: &str, https_only: bool) -> String {
    let text = input.trim();
    if text.is_empty() {
        return String::new();
    }
    let lower = text.to_ascii_lowercase();
    if ["http://", "https://", "file://", "about:", "data:", "view-source:"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        if https_only && is_upgradable_http(text) {
            return https_upgrade(text).unwrap_or_else(|| text.to_string());
        }
        return text.to_string();
    }
    let looks_like_host = !text.contains(char::is_whitespace)
        && (text.contains('.') || lower.starts_with("localhost") || text.contains(':'))
        && url::Url::parse(&format!("https://{text}"))
            .ok()
            .and_then(|u| u.host_str().map(|h| h.contains('.') || h == "localhost" || h.parse::<std::net::IpAddr>().is_ok()))
            .unwrap_or(false);
    if looks_like_host {
        let local = lower.starts_with("localhost") || lower.starts_with("127.");
        return format!("{}://{text}", if local { "http" } else { "https" });
    }
    let encoded: String = url::form_urlencoded::byte_serialize(text.as_bytes()).collect();
    search_template.replace("%s", &encoded)
}

/// Lightweight, best-effort content filter.
///
/// Two layers: (1) top-level and frame navigations to listed hosts are
/// refused in the navigation handler; (2) an injected script stops
/// script-initiated requests (`fetch`, XHR, `sendBeacon`, dynamic
/// `src` assignment) and hides common ad slots. Resources hard-coded in the
/// initial HTML are not intercepted; WebKitGTK only allows that through a
/// web-process extension or compiled content-blocker rules.
pub mod content_filter {
    pub const BLOCKED_HOSTS: &[&str] = &[
        "doubleclick.net",
        "googlesyndication.com",
        "googleadservices.com",
        "adservice.google.com",
        "google-analytics.com",
        "googletagmanager.com",
        "googletagservices.com",
        "amazon-adsystem.com",
        "adnxs.com",
        "criteo.com",
        "criteo.net",
        "taboola.com",
        "outbrain.com",
        "scorecardresearch.com",
        "quantserve.com",
        "moatads.com",
        "hotjar.com",
        "rubiconproject.com",
        "pubmatic.com",
        "openx.net",
        "adsrvr.org",
        "casalemedia.com",
        "smartadserver.com",
        "yieldmo.com",
    ];

    /// Common ad slots, hidden by the built-in list (and by this script's fallback).
    pub const HIDE_SELECTORS: &str =
        "ins.adsbygoogle,[id^='google_ads_iframe'],[id^='div-gpt-ad'],.adsbygoogle,.ad-slot,[data-ad-slot],iframe[src*='doubleclick.net']";

    pub fn is_blocked(url: &str) -> bool {
        let Some(host) = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)) else {
            return false;
        };
        BLOCKED_HOSTS.iter().any(|b| host == *b || host.ends_with(&format!(".{b}")))
    }

    pub fn script() -> String {
        let hosts = serde_json::to_string(BLOCKED_HOSTS).expect("static list serialises");
        let hide = serde_json::to_string(HIDE_SELECTORS).expect("static string serialises");
        crate::browser::scripts::fill(SCRIPT_TEMPLATE, &[("__PRISM_HOSTS__", &hosts), ("__PRISM_HIDE__", &hide)])
    }

    const SCRIPT_TEMPLATE: &str = r#"
(function () {
  if (window.__prismFilter) return;
  window.__prismFilter = true;
  var hosts = __PRISM_HOSTS__;
  function blocked(u) {
    try {
      var h = new URL(String(u), location.href).hostname.toLowerCase();
      for (var i = 0; i < hosts.length; i++) {
        if (h === hosts[i] || h.endsWith("." + hosts[i])) return true;
      }
    } catch (e) {}
    return false;
  }
  if (window.fetch) {
    var f = window.fetch;
    window.fetch = function (input, init) {
      var u = typeof input === "string" ? input : (input && input.url);
      if (u && blocked(u)) return Promise.reject(new TypeError("Blocked by Prism content filter"));
      return f.apply(this, arguments);
    };
  }
  var xo = XMLHttpRequest.prototype.open, xs = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function (m, u) { this.__prismBlocked = blocked(u); return xo.apply(this, arguments); };
  XMLHttpRequest.prototype.send = function () { if (this.__prismBlocked) { this.abort(); return; } return xs.apply(this, arguments); };
  if (navigator.sendBeacon) {
    var sb = navigator.sendBeacon.bind(navigator);
    navigator.sendBeacon = function (u, d) { return blocked(u) ? true : sb(u, d); };
  }
  function guard(proto, prop) {
    var d = Object.getOwnPropertyDescriptor(proto, prop);
    if (!d || !d.set) return;
    Object.defineProperty(proto, prop, {
      get: d.get, configurable: true, enumerable: d.enumerable,
      set: function (v) { if (!blocked(v)) d.set.call(this, v); }
    });
  }
  guard(HTMLScriptElement.prototype, "src");
  guard(HTMLIFrameElement.prototype, "src");
  guard(HTMLImageElement.prototype, "src");
  var sa = Element.prototype.setAttribute;
  Element.prototype.setAttribute = function (n, v) {
    if ((n === "src" || n === "href") && /^(SCRIPT|IFRAME|IMG|LINK)$/.test(this.tagName) && blocked(v)) return;
    return sa.apply(this, arguments);
  };
  var css = __PRISM_HIDE__ + "{display:none!important}";
  function inject() {
    var s = document.createElement("style");
    s.textContent = css;
    (document.head || document.documentElement).appendChild(s);
  }
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", inject, { once: true });
  else inject();
})();
"#;
}

#[cfg(test)]
mod tests {
    use super::*;

    const DDG: &str = "https://duckduckgo.com/?q=%s";

    #[test]
    fn omnibox_normalization() {
        assert_eq!(normalize_input("example.com", DDG, false), "https://example.com");
        assert_eq!(normalize_input("https://a.b/c", DDG, false), "https://a.b/c");
        assert_eq!(normalize_input("localhost:8080", DDG, true), "http://localhost:8080");
        assert_eq!(normalize_input("rust slint", DDG, false), "https://duckduckgo.com/?q=rust+slint");
        assert_eq!(normalize_input("hello", "https://s.test/search?q=%s&x=1", false), "https://s.test/search?q=hello&x=1");
        assert_eq!(normalize_input("http://neverssl.com/", DDG, true), "https://neverssl.com/");
        assert_eq!(normalize_input("http://192.168.1.1/", DDG, true), "http://192.168.1.1/");
        assert_eq!(normalize_input("   ", DDG, false), "");
    }

    #[test]
    fn filter_hosts() {
        assert!(content_filter::is_blocked("https://securepubads.g.doubleclick.net/tag/js/gpt.js"));
        assert!(!content_filter::is_blocked("https://example.com/doubleclick.net"));
    }

    #[test]
    fn ipc_requires_token() {
        let ok = r#"{"type":"prism-shortcut","action":"new-tab","token":"abc"}"#;
        let forged = r#"{"type":"prism-shortcut","action":"close-tab","token":"nope"}"#;
        assert!(matches!(parse_ipc(1, ok, "abc", "nt"), Some(EngineEvent::Shortcut { action }) if action == "new-tab"));
        assert!(parse_ipc(1, forged, "abc", "nt").is_none());
        let find = r#"{"type":"prism-find","current":2,"total":5,"token":"abc"}"#;
        assert!(matches!(parse_ipc(3, find, "abc", "nt"), Some(EngineEvent::FindResult { tab: 3, current: 2, total: 5 })));
        let pointer = r#"{"type":"prism-pointer","token":"abc"}"#;
        assert!(matches!(parse_ipc(1, pointer, "abc", "nt"), Some(EngineEvent::PagePointerDown)));
        assert!(parse_ipc(1, r#"{"type":"prism-pointer","token":"nt"}"#, "abc", "nt").is_none());
    }

    #[test]
    fn newtab_ipc_needs_its_own_token() {
        let parse = |body: &str| parse_ipc(4, body, "abc", "nt");
        let theme = r#"{"type":"prism-newtab","action":"theme","theme":"forest_slate","token":"nt"}"#;
        assert_eq!(
            parse(theme).map(|e| match e {
                EngineEvent::NewTab { tab: 4, action } => Some(action),
                _ => None,
            }),
            Some(Some(NewTabAction::Theme(NewTabTheme::ForestSlate)))
        );
        // The chrome token does not unlock New Tab actions, nor the reverse.
        assert!(parse(r#"{"type":"prism-newtab","action":"reset-wallpaper","token":"abc"}"#).is_none());
        assert!(parse(r#"{"type":"prism-shortcut","action":"new-tab","token":"nt"}"#).is_none());
        assert!(parse(r#"{"type":"prism-newtab","action":"theme","theme":"neon","token":"nt"}"#).is_none());
        let dim = parse(r#"{"type":"prism-newtab","action":"dim","value":2.5,"token":"nt"}"#);
        assert!(matches!(dim, Some(EngineEvent::NewTab { action: NewTabAction::Dim(d), .. }) if d == crate::config::NEWTAB_DIM_MAX));
        assert!(matches!(
            parse(r#"{"type":"prism-newtab","action":"choose-wallpaper","token":"nt"}"#),
            Some(EngineEvent::NewTab { action: NewTabAction::ChooseWallpaper, .. })
        ));
    }

    #[test]
    fn newtab_shortcut_ipc_is_bounded() {
        let parse = |body: &str| match parse_ipc(4, body, "abc", "nt") {
            Some(EngineEvent::NewTab { action, .. }) => Some(action),
            _ => None,
        };
        let msg = |action: &str, extra: &str| format!(r#"{{"type":"prism-newtab","token":"nt","action":"{action}"{extra}}}"#);

        assert_eq!(parse(&msg("rows", r#","value":2"#)), Some(NewTabAction::Rows(2)));
        assert_eq!(parse(&msg("rows", r#","value":3"#)), None);
        assert_eq!(parse(&msg("rows", r#","value":0"#)), None);
        assert_eq!(
            parse(&msg("weather", r#","enabled":true,"city":"  Denizli ""#)),
            Some(NewTabAction::Weather { enabled: true, city: "Denizli".into() })
        );
        let long_city = "x".repeat(300);
        let Some(NewTabAction::Weather { city, .. }) = parse(&msg("weather", &format!(r#","enabled":false,"city":"{long_city}""#))) else {
            panic!("weather")
        };
        assert_eq!(city.chars().count(), crate::config::NEWTAB_WEATHER_CITY_MAX);

        assert_eq!(
            parse(&msg("shortcut-add", r#","url":"github.com","title":"GH""#)),
            Some(NewTabAction::AddShortcut { url: "github.com".into(), title: "GH".into() })
        );
        assert_eq!(
            parse(&msg("shortcut-pin", r#","slot":15,"url":"https://a.test/","title":"A""#)),
            Some(NewTabAction::Pin { slot: 15, url: "https://a.test/".into(), title: "A".into() })
        );
        assert_eq!(parse(&msg("shortcut-pin", r#","slot":16,"url":"https://a.test/""#)), None, "slot out of range");
        assert_eq!(parse(&msg("shortcut-pin", r#","slot":-1,"url":"https://a.test/""#)), None);
        assert_eq!(parse(&msg("shortcut-unpin", r#","slot":3"#)), Some(NewTabAction::Unpin { slot: 3 }));
        assert_eq!(
            parse(&msg("shortcut-remove", r#","slot":2,"url":"https://a.test/""#)),
            Some(NewTabAction::Remove { slot: 2, url: "https://a.test/".into() })
        );

        let long_url = format!("https://a.test/{}", "p".repeat(MAX_SHORTCUT_URL));
        assert_eq!(parse(&msg("shortcut-add", &format!(r#","url":"{long_url}""#))), None, "oversized URL");
        assert_eq!(parse(&msg("shortcut-add", r#","url":"   ""#)), None, "empty URL");
        let long_title = "t".repeat(500);
        let Some(NewTabAction::AddShortcut { title, .. }) = parse(&msg("shortcut-add", &format!(r#","url":"a.test","title":"{long_title}""#))) else {
            panic!("add")
        };
        assert_eq!(title.chars().count(), MAX_SHORTCUT_TITLE);

        // A wrong token never gets through.
        assert!(parse_ipc(4, r#"{"type":"prism-newtab","token":"abc","action":"shortcut-unpin","slot":0}"#, "abc", "nt").is_none());
    }

    /// Replays `transition` and tracks which containers are X-mapped.
    fn run(steps: &[(Option<i32>, bool)]) -> Vec<std::collections::BTreeSet<i32>> {
        let (mut shown, mut covered) = (None, false);
        let mut mapped = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for &(active, overlay) in steps {
            let (ops, s, c) = transition(shown, covered, active, overlay);
            for op in ops {
                match op {
                    Op::Hide(id) | Op::Unmap(id) => {
                        mapped.remove(&id);
                    }
                    Op::Show(id) | Op::Map(id) => {
                        mapped.insert(id);
                    }
                }
            }
            (shown, covered) = (s, c);
            assert!(mapped.len() <= 1, "two containers mapped: {mapped:?}");
            out.push(mapped.clone());
        }
        out
    }

    #[test]
    fn overlay_hides_and_restores_without_gtk_hide() {
        assert_eq!(transition(Some(1), false, Some(1), true).0, vec![Op::Unmap(1)]);
        assert_eq!(transition(Some(1), true, Some(1), false).0, vec![Op::Map(1)]);
        assert!(transition(Some(1), true, Some(1), true).0.is_empty());
        assert!(transition(Some(1), false, Some(1), false).0.is_empty());
    }

    #[test]
    fn overlay_wins_over_a_tab_switch() {
        let set = |ids: &[i32]| ids.iter().copied().collect::<std::collections::BTreeSet<_>>();
        let states = run(&[
            (Some(1), false), // tab 1 shown
            (Some(1), true),  // overlay opens: unmapped
            (Some(2), true),  // tab 2 becomes active under the overlay: nothing mapped
            (Some(3), true),  // and again
            (Some(3), false), // overlay closes: only tab 3
            (Some(1), false), // plain tab switch
            (None, false),    // last tab closed
        ]);
        assert_eq!(states, vec![set(&[1]), set(&[]), set(&[]), set(&[]), set(&[3]), set(&[1]), set(&[])]);
        // The old tab is GTK-hidden when the switch happens under the overlay.
        assert_eq!(transition(Some(1), true, Some(2), true), (vec![Op::Hide(1)], None, false));
    }

    #[test]
    fn user_content_links() {
        assert!(is_user_content_url("https://update.greasyfork.org/scripts/1/Name.user.js"));
        assert!(is_user_content_url("https://x.test/s/Dark.USER.CSS?v=2"));
        assert!(is_user_content_url("file:///home/u/a.user.js"));
        assert!(!is_user_content_url("https://x.test/app.js"));
        assert!(!is_user_content_url("https://x.test/?f=a.user.js"), "only the path counts");
        assert!(!is_user_content_url("data:text/plain,a.user.js"));
    }

    #[test]
    fn origins() {
        assert_eq!(origin_of("https://a.test:8443/x?y"), "https://a.test:8443");
        assert_eq!(https_upgrade("http://a.test/p").as_deref(), Some("https://a.test/p"));
    }
}
