//! One web page: a windowless CEF browser, its frames and its content bridge.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use cef::*;
use serde_json::{Value, json};

use super::client::{EngineEvent, PrismClient};
use super::surface::Surface;
use super::{FRAME_RATE, cdp, emit, hardware_usable, history, on_ui};

pub type ViewId = u32;

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// Pages whose browser exists; shutdown waits for it to empty.
static LIVE: (Mutex<Vec<View>>, Condvar) = (Mutex::new(Vec::new()), Condvar::new());

/// Close every page and wait until CEF has released them; call before `cef::shutdown()`.
pub fn close_all() {
    let views = lock(&LIVE.0).clone();
    for view in views {
        view.close();
    }
    let live = lock(&LIVE.0);
    let _ = LIVE.1.wait_timeout_while(live, std::time::Duration::from_secs(5), |l| !l.is_empty());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    Tab,
    /// The pop-up of an extension's toolbar button.
    ExtensionPopup,
}

pub struct Inner {
    pub id: ViewId,
    pub kind: ViewKind,
    pub surface: Surface,
    /// The open `<select>` list, drawn above the page.
    pub popup: Surface,
    pub popup_rect: Mutex<Option<Rect>>,
    pub browser: Mutex<Option<Browser>>,
    /// Address of the main frame, readable from CEF's IO thread.
    pub url: Mutex<String>,
    pub cdp: cdp::Channel,
    pub blocked: AtomicU32,
    /// The http address an automatic https upgrade started from.
    pub upgraded_from: Mutex<Option<String>>,
    /// The https address whose certificate error ended an upgrade.
    pub undone_upgrade: Mutex<Option<String>>,
    pub hardware: bool,
    /// The window that shows the page.
    window: AtomicU32,
    /// A `Frame` event is already on its way to the UI.
    pub frame_pending: AtomicBool,
    /// A drag that started inside the page and that Prism plays through itself.
    pub dragging: Mutex<Option<DragData>>,
    /// The left button is down, as far as Chromium has been told (written on the CEF UI thread).
    pub left_down: AtomicBool,
    /// The page took the last drag position as a target.
    pub drag_accepted: AtomicBool,
    width: AtomicI32,
    height: AtomicI32,
    scale: AtomicU32,
    start_url: Mutex<Option<String>>,
    /// The blank entry below the first address is still in the back stack.
    placeholder: AtomicBool,
    closed: AtomicBool,
}

/// Cheap handle; clones refer to the same page. Every call is safe from any thread.
#[derive(Clone)]
pub struct View(Arc<Inner>);

impl std::ops::Deref for View {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Window geometry a view starts with.
#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    pub width: i32,
    pub height: i32,
    pub scale: f32,
}

impl View {
    fn allocate(kind: ViewKind, geometry: Geometry, window: u32, start_url: Option<String>) -> Self {
        Self(Arc::new(Inner {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            kind,
            surface: Surface::for_window(window),
            popup: Surface::for_window(window),
            popup_rect: Mutex::default(),
            browser: Mutex::default(),
            url: Mutex::new(start_url.clone().unwrap_or_default()),
            cdp: cdp::Channel::default(),
            blocked: AtomicU32::new(0),
            upgraded_from: Mutex::default(),
            undone_upgrade: Mutex::default(),
            hardware: hardware_usable(window),
            window: AtomicU32::new(window),
            frame_pending: AtomicBool::new(false),
            dragging: Mutex::default(),
            left_down: AtomicBool::new(false),
            drag_accepted: AtomicBool::new(false),
            width: AtomicI32::new(geometry.width.max(1)),
            height: AtomicI32::new(geometry.height.max(1)),
            scale: AtomicU32::new(geometry.scale.to_bits()),
            start_url: Mutex::new(start_url),
            placeholder: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }))
    }

    /// Open a page. Nothing is loaded until the content bridge is in place, so
    /// even the first document runs with it.
    pub fn open(kind: ViewKind, url: &str, geometry: Geometry, window: u32) -> Self {
        let view = Self::allocate(kind, geometry, window, Some(url.to_string()));
        let created = view.clone();
        on_ui(move || {
            let ok = browser_host_create_browser(
                Some(&created.window_info()),
                Some(&mut PrismClient::new(created.clone())),
                Some(&history::BLANK.into()),
                Some(&browser_settings()),
                None,
                None,
            );
            if ok != 1 {
                emit(EngineEvent::Closed { view: created.id });
            }
        });
        view
    }

    /// The view of a window a page is opening (`window.open`); CEF creates its browser.
    pub fn for_popup(opener: &View) -> Self {
        Self::allocate(ViewKind::Tab, opener.geometry(), opener.window.load(Ordering::Relaxed), None)
    }

    /// Show the page in another window from the next frame on.
    pub fn move_to(&self, window: u32) {
        self.window.store(window, Ordering::Relaxed);
        self.surface.set_window(window);
        self.popup.set_window(window);
    }

    pub fn window_info(&self) -> WindowInfo {
        WindowInfo {
            windowless_rendering_enabled: 1,
            shared_texture_enabled: i32::from(self.hardware),
            runtime_style: RuntimeStyle::ALLOY,
            ..Default::default()
        }
    }

    pub fn geometry(&self) -> Geometry {
        Geometry {
            width: self.width.load(Ordering::Relaxed),
            height: self.height.load(Ordering::Relaxed),
            scale: f32::from_bits(self.scale.load(Ordering::Relaxed)),
        }
    }

    /// CEF created the browser. Called from inside `on_after_created`, so it only
    /// stores the handle; everything that talks to the browser runs afterwards.
    pub(super) fn attached(&self, browser: &Browser) {
        *lock(&self.browser) = Some(browser.clone());
        lock(&LIVE.0).push(self.clone());
        let view = self.clone();
        on_ui(move || view.start());
    }

    /// The first thing done with a fresh browser, outside of CEF's callback.
    fn start(&self) {
        let Some(host) = self.browser().and_then(|b| b.host()) else { return };
        if self.closed.load(Ordering::Relaxed) {
            host.close_browser(1);
            return;
        }
        if self.kind == ViewKind::ExtensionPopup {
            host.set_auto_resize_enabled(1, Some(&Size { width: 25, height: 25 }), Some(&Size { width: 800, height: 600 }));
        }
        let url = lock(&self.start_url).take();
        let view = self.clone();
        cdp::attach(self, move || {
            if let Some(url) = url {
                view.placeholder.store(url != history::BLANK, Ordering::Relaxed);
                view.navigate(&url);
            }
        });
    }

    /// CEF is about to destroy the browser. Called from inside `on_before_close`:
    /// releasing handles and observers waits until that callback has returned.
    pub(super) fn detached(&self) {
        let view = self.clone();
        on_ui(move || {
            *lock(&view.browser) = None;
            view.cdp.close();
            {
                let mut live = lock(&LIVE.0);
                live.retain(|v| v.id != view.id);
                LIVE.1.notify_all();
            }
            emit(EngineEvent::Closed { view: view.id });
        });
    }

    pub fn browser(&self) -> Option<Browser> {
        lock(&self.browser).clone()
    }

    /// Run `f` with the browser host on CEF's UI thread.
    pub fn with_host(&self, f: impl FnOnce(&Browser, &BrowserHost) + Send + 'static) {
        let view = self.clone();
        on_ui(move || {
            if let Some(browser) = view.browser()
                && let Some(host) = browser.host()
            {
                f(&browser, &host);
            }
        });
    }

    pub fn with_frame(&self, f: impl FnOnce(&Frame) + Send + 'static) {
        self.with_host(move |browser, _| {
            if let Some(frame) = browser.focused_frame().or_else(|| browser.main_frame()) {
                f(&frame);
            }
        });
    }

    fn navigate(&self, url: &str) {
        if let Some(frame) = self.browser().and_then(|b| b.main_frame()) {
            frame.load_url(Some(&url.into()));
        }
    }

    pub fn load(&self, url: &str) {
        {
            // Not created yet: load this instead of the first address.
            let mut start = lock(&self.start_url);
            if start.is_some() {
                *start = Some(url.to_string());
                return;
            }
        }
        let (view, url) = (self.clone(), url.to_string());
        on_ui(move || view.navigate(&url));
    }

    /// A document committed: if it is the first one asked for, forget the
    /// placeholder below it.
    pub(super) fn drop_placeholder(&self, url: &str) {
        if url == history::BLANK || !self.placeholder.swap(false, Ordering::Relaxed) {
            return;
        }
        let view = self.clone();
        cdp::call(self, None, "Page.resetNavigationHistory", json!({}), move |_| {
            // Pruning changes no loading state, so nothing else reports it.
            if let Some(browser) = view.browser() {
                emit(EngineEvent::History {
                    view: view.id,
                    back: history::can_go_back(&browser),
                    forward: browser.can_go_forward() == 1,
                });
            }
        });
    }

    pub fn go_back(&self) {
        self.with_host(|browser, _| {
            if history::can_go_back(browser) {
                browser.go_back();
            }
        });
    }

    pub fn current_url(&self) -> String {
        lock(&self.url).clone()
    }

    pub fn set_geometry(&self, geometry: Geometry) {
        let old = self.geometry();
        self.width.store(geometry.width.max(1), Ordering::Relaxed);
        self.height.store(geometry.height.max(1), Ordering::Relaxed);
        self.scale.store(geometry.scale.to_bits(), Ordering::Relaxed);
        let rescaled = (old.scale - geometry.scale).abs() > f32::EPSILON;
        if rescaled || old.width != geometry.width || old.height != geometry.height {
            self.with_host(move |_, host| {
                if rescaled {
                    host.notify_screen_info_changed();
                }
                host.was_resized();
            });
        }
    }

    pub fn set_visible(&self, visible: bool) {
        self.with_host(move |_, host| {
            host.was_hidden(i32::from(!visible));
            if visible {
                host.invalidate(PaintElementType::VIEW);
            }
        });
    }

    pub fn set_focus(&self, focused: bool) {
        self.with_host(move |_, host| host.set_focus(i32::from(focused)));
    }

    pub fn set_muted(&self, muted: bool) {
        self.with_host(move |_, host| host.set_audio_muted(i32::from(muted)));
    }

    /// `factor` 1.0 = 100 %.
    pub fn set_zoom(&self, factor: f64) {
        self.with_host(move |_, host| host.set_zoom_level(factor.ln() / 1.2f64.ln()));
    }

    pub fn find(&self, text: &str, forward: bool, match_case: bool, next: bool) {
        let text = text.to_string();
        self.with_host(move |_, host| {
            if text.is_empty() {
                host.stop_finding(1);
            } else {
                host.find(Some(&text.as_str().into()), i32::from(forward), i32::from(match_case), i32::from(next));
            }
        });
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.with_host(|_, host| host.close_browser(1));
    }

    /// Close if the page agrees; it may ask first (`beforeunload`).
    pub fn request_close(&self) {
        self.with_host(|_, host| host.close_browser(0));
    }

    /// Evaluate in Prism's isolated world of the top document.
    pub fn eval_isolated(&self, code: String, done: impl FnOnce(Option<Value>) + Send + 'static) {
        let Some(context) = self.cdp.main_context() else {
            done(None);
            return;
        };
        let params = json!({
            "expression": code, "contextId": context, "returnByValue": true, "awaitPromise": true, "userGesture": true
        });
        cdp::call(self, None, "Runtime.evaluate", params, move |reply| {
            done(reply.ok().and_then(|r| r.pointer("/result/value").cloned()));
        });
    }

    pub fn show_dev_tools(&self, inspect: Option<(i32, i32)>) {
        self.with_host(move |_, host| {
            let info = WindowInfo {
                window_name: "Prism DevTools".into(),
                bounds: Rect { x: 0, y: 0, width: 1100, height: 760 },
                ..Default::default()
            };
            let point = inspect.map(|(x, y)| Point { x, y });
            host.show_dev_tools(Some(&info), None, None, point.as_ref());
        });
    }

    pub fn toggle_dev_tools(&self) {
        let view = self.clone();
        self.with_host(move |_, host| {
            if host.has_dev_tools() == 1 {
                host.close_dev_tools();
            } else {
                view.show_dev_tools(None);
            }
        });
    }
}

/// How long a new page may take to paint before its blank first frame is shown after all.
const FIRST_PAINT_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

/// How long a frame of the old colour scheme can still be on its way after the page has drawn one
/// in the new: two display frames, one to composite and one to hand over.
fn scheme_settle() -> std::time::Duration {
    std::time::Duration::from_micros(2_000_000 / FRAME_RATE as u64)
}

impl View {
    /// Tell the UI once; it always draws the newest frame.
    pub fn frame_ready(&self) {
        if !self.frame_pending.swap(true, Ordering::AcqRel) {
            emit(EngineEvent::Frame { view: self.id });
        }
    }

    /// A navigation to another document has begun (a reload, Back or Forward, a link, an address).
    ///
    /// With a dark colour scheme the page that is being created paints, before it commits, in the
    /// browser's own light one: Chromium only restores the emulated scheme (see
    /// [`cdp::reapply_color_scheme`]) when the page commits, and those frames are real, not blank,
    /// pictures that arrive in front of the dark page. Nothing is shown from now until the commit
    /// ([`View::hold_frame`]), or until it is clear that there will be none
    /// ([`View::navigation_stopped`]), but never for longer than [`FIRST_PAINT_WAIT`].
    pub fn navigation_started(&self) {
        if cdp::is_dark() {
            let epoch = self.surface.hold_navigation();
            self.flush_later(epoch);
        }
    }

    /// The load ended. If the page never committed (a download, a cancelled load), what was held
    /// back since [`View::navigation_started`] is shown now.
    pub fn navigation_stopped(&self) {
        if self.surface.end_navigation() {
            self.frame_ready();
        }
    }

    /// A page was committed: keep showing what is on screen until it has painted (see
    /// [`Surface::hold`]), but not for longer than [`FIRST_PAINT_WAIT`].
    ///
    /// With a dark colour scheme, frames are also kept back until the page has taken the scheme
    /// again. A new document, or one restored from the back/forward cache, starts in the browser's
    /// own (light) scheme and gets the emulated one only when the renderer's main thread gets to it,
    /// so a page that is busy can paint first. [`cdp::reapply_color_scheme`] says when the page has
    /// drawn a frame of the right one; [`scheme_settle`] later the newest frame is the page. In a
    /// light scheme nothing is different, and nothing waits.
    pub fn hold_frame(&self) {
        let settle = cdp::is_dark();
        let epoch = self.surface.hold(settle);
        self.flush_later(epoch);
        if settle {
            let view = self.clone();
            cdp::reapply_color_scheme(self, move || {
                crate::services::get().runtime.spawn(async move {
                    tokio::time::sleep(scheme_settle()).await;
                    if view.surface.settle(epoch) {
                        view.frame_ready();
                    }
                });
            });
        }
    }

    /// Whatever the page did, a hold ends after [`FIRST_PAINT_WAIT`].
    fn flush_later(&self, epoch: u64) {
        let view = self.clone();
        crate::services::get().runtime.spawn(async move {
            tokio::time::sleep(FIRST_PAINT_WAIT).await;
            if view.surface.flush(Some(epoch)) {
                view.frame_ready();
            }
        });
    }

    /// The page has painted: what Chromium sent last is the page itself, not a placeholder.
    pub fn release_frame(&self) {
        if self.surface.release() {
            self.frame_ready();
        }
    }
}

pub fn browser_settings() -> BrowserSettings {
    BrowserSettings { windowless_frame_rate: FRAME_RATE, background_color: 0xffff_ffff, ..Default::default() }
}
