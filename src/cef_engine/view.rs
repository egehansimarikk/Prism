//! One web page: a windowless CEF browser, its frames and its content bridge.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use cef::*;
use serde_json::{Value, json};

use super::client::{EngineEvent, PrismClient};
use super::surface::Surface;
use super::{FRAME_RATE, cdp, emit, hardware_usable, on_ui};

pub type ViewId = u32;

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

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
    pub hardware: bool,
    /// A `Frame` event is already on its way to the UI.
    pub frame_pending: AtomicBool,
    pub dragging: Mutex<Option<DragData>>,
    width: AtomicI32,
    height: AtomicI32,
    scale: AtomicU32,
    start_url: Mutex<Option<String>>,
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
    fn allocate(kind: ViewKind, geometry: Geometry, start_url: Option<String>) -> Self {
        Self(Arc::new(Inner {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            kind,
            surface: Surface::default(),
            popup: Surface::default(),
            popup_rect: Mutex::default(),
            browser: Mutex::default(),
            url: Mutex::new(start_url.clone().unwrap_or_default()),
            cdp: cdp::Channel::default(),
            blocked: AtomicU32::new(0),
            upgraded_from: Mutex::default(),
            hardware: hardware_usable(),
            frame_pending: AtomicBool::new(false),
            dragging: Mutex::default(),
            width: AtomicI32::new(geometry.width.max(1)),
            height: AtomicI32::new(geometry.height.max(1)),
            scale: AtomicU32::new(geometry.scale.to_bits()),
            start_url: Mutex::new(start_url),
            closed: AtomicBool::new(false),
        }))
    }

    /// Open a page. Nothing is loaded until the content bridge is in place, so
    /// even the first document runs with it.
    pub fn open(kind: ViewKind, url: &str, geometry: Geometry) -> Self {
        let view = Self::allocate(kind, geometry, Some(url.to_string()));
        let created = view.clone();
        on_ui(move || {
            let ok = browser_host_create_browser(
                Some(&created.window_info()),
                Some(&mut PrismClient::new(created.clone())),
                Some(&"about:blank".into()),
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
        Self::allocate(ViewKind::Tab, opener.geometry(), None)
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

    /// CEF created the browser (its UI thread).
    pub(super) fn attached(&self, browser: &Browser) {
        *lock(&self.browser) = Some(browser.clone());
        if self.closed.load(Ordering::Relaxed) {
            if let Some(host) = browser.host() {
                host.close_browser(1);
            }
            return;
        }
        if self.kind == ViewKind::ExtensionPopup
            && let Some(host) = browser.host()
        {
            host.set_auto_resize_enabled(1, Some(&Size { width: 25, height: 25 }), Some(&Size { width: 800, height: 600 }));
        }
        let url = lock(&self.start_url).take();
        let view = self.clone();
        cdp::attach(self, move || {
            if let Some(url) = url {
                view.navigate(&url);
            }
        });
    }

    pub(super) fn detached(&self) {
        *lock(&self.browser) = None;
        self.cdp.close();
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

pub fn browser_settings() -> BrowserSettings {
    BrowserSettings { windowless_frame_rate: FRAME_RATE, background_color: 0xffff_ffff, ..Default::default() }
}
