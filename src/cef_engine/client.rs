//! CEF's callbacks, turned into [`EngineEvent`]s for the UI thread.
//!
//! Decisions that cannot wait (is this request blocked? may this window open?)
//! are made here from thread-safe state; everything else is reported.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use cef::*;

use super::{certs, history};
use super::view::{View, ViewId, browser_settings, lock};
use super::{emit, hardware_failed, opt_text, text};
use crate::system::file_drag::dnd_log;
use crate::services;

/// What the pointer should look like.
pub use slint::private_unstable_api::re_exports::BuiltInMouseCursor as Cursor;

#[derive(Debug, Clone, Default)]
pub struct MenuContext {
    pub x: i32,
    pub y: i32,
    pub link: String,
    pub image: String,
    pub media: String,
    pub selection: String,
    pub editable: bool,
    pub misspelled: String,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    LeavePage,
}

/// Something a page waits for; answered exactly once, refused when dropped by the UI.
pub enum Question {
    Dialog { kind: DialogKind, origin: String, message: String, default: String, callback: JsdialogCallback },
    Permission { origin: String, what: Vec<&'static str>, callback: PermissionPromptCallback },
    Media { origin: String, camera: bool, microphone: bool, requested: u32, callback: MediaAccessCallback },
    Login { host: String, realm: String, callback: AuthCallback },
}

pub enum EngineEvent {
    Frame { view: ViewId },
    Created { view: ViewId },
    Closed { view: ViewId },
    Crashed { view: ViewId },
    HardwareFailed,
    Address { view: ViewId, url: String },
    Title { view: ViewId, title: String },
    Loading { view: ViewId, loading: bool, back: bool, forward: bool },
    /// The back stack changed without a load.
    History { view: ViewId, back: bool, forward: bool },
    Progress { view: ViewId, progress: f64 },
    Loaded { view: ViewId, url: String, status: i32 },
    /// The icon URLs the page advertises.
    FaviconUrls { view: ViewId, urls: Vec<String> },
    Status { view: ViewId, text: String },
    Tooltip { view: ViewId, text: String },
    Cursor { view: ViewId, cursor: Cursor },
    Fullscreen { view: ViewId, on: bool },
    /// An extension's pop-up wants this size.
    AutoResize { view: ViewId, width: i32, height: i32 },
    Found { view: ViewId, count: i32, current: i32 },
    Menu { view: ViewId, context: Box<MenuContext> },
    Ask { view: ViewId, question: Question },
    /// The page took back a question (navigation, closed frame).
    Unask { view: ViewId },
    /// `window.open`: CEF is creating the browser of `popup`.
    Popup { opener: ViewId, popup: View, foreground: bool },
    PopupBlocked { view: ViewId, url: String },
    OpenTab { opener: ViewId, url: String, foreground: bool },
    InstallScript { url: String },
    OpenExternal { view: ViewId, url: String },
    DownloadsChanged,
    Ime { view: ViewId, x: i32, y: i32, width: i32, height: i32 },
    /// Another `prism` was started for this profile.
    Relaunched { args: Vec<String>, app: Option<String> },
}

impl EngineEvent {
    /// The page the event is about; None for events about the whole browser.
    pub fn view(&self) -> Option<ViewId> {
        match self {
            Self::Frame { view }
            | Self::Created { view }
            | Self::Closed { view }
            | Self::Crashed { view }
            | Self::Address { view, .. }
            | Self::Title { view, .. }
            | Self::Loading { view, .. }
            | Self::History { view, .. }
            | Self::Progress { view, .. }
            | Self::Loaded { view, .. }
            | Self::FaviconUrls { view, .. }
            | Self::Status { view, .. }
            | Self::Tooltip { view, .. }
            | Self::Cursor { view, .. }
            | Self::Fullscreen { view, .. }
            | Self::AutoResize { view, .. }
            | Self::Found { view, .. }
            | Self::Menu { view, .. }
            | Self::Ask { view, .. }
            | Self::Unask { view }
            | Self::PopupBlocked { view, .. }
            | Self::OpenExternal { view, .. }
            | Self::Ime { view, .. } => Some(*view),
            Self::Popup { opener, .. } | Self::OpenTab { opener, .. } => Some(*opener),
            Self::HardwareFailed | Self::InstallScript { .. } | Self::DownloadsChanged | Self::Relaunched { .. } => None,
        }
    }
}

wrap_client! {
    pub struct PrismClient {
        view: View,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(Render::new(self.view.clone())) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(Display::new(self.view.clone())) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(LifeSpan::new(self.view.clone())) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(Load::new(self.view.clone())) }
        fn request_handler(&self) -> Option<RequestHandler> { Some(Requests::new(self.view.clone())) }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> { Some(Menus::new(self.view.clone())) }
        fn jsdialog_handler(&self) -> Option<JsdialogHandler> { Some(Dialogs::new(self.view.clone())) }
        fn dialog_handler(&self) -> Option<DialogHandler> { Some(Files::new()) }
        fn find_handler(&self) -> Option<FindHandler> { Some(Find::new(self.view.clone())) }
        fn permission_handler(&self) -> Option<PermissionHandler> { Some(Permissions::new(self.view.clone())) }
        fn download_handler(&self) -> Option<DownloadHandler> { Some(Downloads::new()) }
    }
}

wrap_render_handler! {
    struct Render {
        view: View,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            let g = self.view.geometry();
            if let Some(rect) = rect {
                *rect = Rect { x: 0, y: 0, width: g.width, height: g.height };
            }
        }

        fn screen_point(
            &self, _browser: Option<&mut Browser>, view_x: i32, view_y: i32,
            screen_x: Option<&mut i32>, screen_y: Option<&mut i32>,
        ) -> i32 {
            if let (Some(x), Some(y)) = (screen_x, screen_y) {
                (*x, *y) = (view_x, view_y);
            }
            1
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> i32 {
            let Some(info) = info else { return 0 };
            let g = self.view.geometry();
            let rect = Rect { x: 0, y: 0, width: g.width, height: g.height };
            info.device_scale_factor = g.scale;
            info.depth = 24;
            info.depth_per_component = 8;
            info.rect = rect.clone();
            info.available_rect = rect;
            1
        }

        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: i32) {
            if show == 0 {
                *lock(&self.view.popup_rect) = None;
                self.view.popup.clear();
                self.frame();
            }
        }

        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            *lock(&self.view.popup_rect) = rect.cloned();
        }

        fn on_paint(
            &self, _browser: Option<&mut Browser>, type_: PaintElementType, dirty_rects: Option<&[Rect]>,
            buffer: *const u8, width: i32, height: i32,
        ) {
            if buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            // SAFETY: CEF passes width×height BGRA pixels, valid during this call.
            let pixels = unsafe { std::slice::from_raw_parts(buffer, width as usize * height as usize * 4) };
            self.target(type_).paint(pixels, width, height, dirty_rects.unwrap_or_default());
            self.frame();
        }

        fn on_accelerated_paint(
            &self, _browser: Option<&mut Browser>, type_: PaintElementType, _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            let Some(info) = info else { return };
            if self.target(type_).paint_accelerated(info) {
                self.frame();
            } else if hardware_failed() {
                emit(EngineEvent::HardwareFailed);
            }
        }

        fn start_dragging(
            &self, browser: Option<&mut Browser>, drag_data: Option<&mut DragData>, allowed_ops: DragOperationsMask, x: i32, y: i32,
        ) -> i32 {
            let (Some(host), Some(data)) = (browser.and_then(|b| b.host()), drag_data) else { return 0 };
            if !self.view.left_down.load(Ordering::Acquire) {
                // Blink only gets here after a delay: the button may be up already, and then
                // nothing would ever end this drag. Say so at once.
                dnd_log!("drag began after the button went up; ended at once");
                host.drag_source_ended_at(x, y, cef::sys::cef_drag_operations_mask_t::DRAG_OPERATION_NONE.into());
                host.drag_source_system_drag_ended();
                return 1;
            }
            // Dragging works inside the page; the page is both source and target.
            let Some(mut data) = ImplDragData::clone(data) else { return 0 };
            data.reset_file_contents();
            let event = MouseEvent { x, y, modifiers: 0 };
            self.view.drag_accepted.store(false, Ordering::Release);
            host.drag_target_drag_enter(Some(&mut data), Some(&event), allowed_ops);
            *lock(&self.view.dragging) = Some(data);
            1
        }

        fn update_drag_cursor(&self, _browser: Option<&mut Browser>, operation: DragOperationsMask) {
            // Whether the page takes what is over it; 0 = no.
            dnd_log!("page answers: drag operation {}", operation.as_ref().0);
            self.view.drag_accepted.store(operation.as_ref().0 != 0, Ordering::Release);
        }

        fn on_ime_composition_range_changed(
            &self, _browser: Option<&mut Browser>, _selected_range: Option<&Range>, character_bounds: Option<&[Rect]>,
        ) {
            if let Some(r) = character_bounds.and_then(|b| b.last()) {
                emit(EngineEvent::Ime { view: self.view.id, x: r.x, y: r.y, width: r.width, height: r.height });
            }
        }
    }
}

impl Render {
    fn target(&self, kind: PaintElementType) -> &super::surface::Surface {
        if kind == PaintElementType::POPUP { &self.view.popup } else { &self.view.surface }
    }

    /// Tell the UI once; it always draws the newest frame.
    fn frame(&self) {
        self.view.frame_ready();
    }
}

fn cursor(kind: CursorType) -> Cursor {
    match kind {
        CursorType::HAND => Cursor::Pointer,
        CursorType::IBEAM | CursorType::VERTICALTEXT => Cursor::Text,
        CursorType::CROSS | CursorType::CELL => Cursor::Crosshair,
        CursorType::WAIT => Cursor::Wait,
        CursorType::PROGRESS => Cursor::Progress,
        CursorType::HELP => Cursor::Help,
        CursorType::MOVE => Cursor::Move,
        CursorType::NONE => Cursor::None,
        CursorType::NOTALLOWED | CursorType::NODROP | CursorType::DND_NONE => Cursor::NotAllowed,
        CursorType::GRAB => Cursor::Grab,
        CursorType::GRABBING | CursorType::DND_MOVE => Cursor::Grabbing,
        CursorType::COPY | CursorType::DND_COPY => Cursor::Copy,
        CursorType::ALIAS | CursorType::DND_LINK => Cursor::Alias,
        CursorType::EASTRESIZE | CursorType::WESTRESIZE | CursorType::EASTWESTRESIZE => Cursor::EwResize,
        CursorType::COLUMNRESIZE => Cursor::ColResize,
        CursorType::ROWRESIZE => Cursor::RowResize,
        CursorType::NORTHRESIZE | CursorType::SOUTHRESIZE | CursorType::NORTHSOUTHRESIZE => Cursor::NsResize,
        CursorType::NORTHEASTRESIZE | CursorType::SOUTHWESTRESIZE | CursorType::NORTHEASTSOUTHWESTRESIZE => Cursor::NeswResize,
        CursorType::NORTHWESTRESIZE | CursorType::SOUTHEASTRESIZE | CursorType::NORTHWESTSOUTHEASTRESIZE => Cursor::NwseResize,
        _ => Cursor::Default,
    }
}

wrap_display_handler! {
    struct Display {
        view: View,
    }

    impl DisplayHandler {
        fn on_address_change(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, url: Option<&CefString>) {
            if !frame.is_some_and(|f| f.is_main() == 1) {
                return;
            }
            let url = opt_text(url);
            if url == "about:blank" && lock(&self.view.url).as_str() != url && self.view.cdp.main_context().is_none() {
                return; // The empty document every tab starts with.
            }
            {
                let mut current = lock(&self.view.url);
                if services::host_of(&current) != services::host_of(&url) {
                    self.view.blocked.store(0, Ordering::Relaxed);
                }
                current.clone_from(&url);
            }
            emit(EngineEvent::Address { view: self.view.id, url });
        }

        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            emit(EngineEvent::Title { view: self.view.id, title: opt_text(title) });
        }

        fn on_favicon_urlchange(&self, _browser: Option<&mut Browser>, icon_urls: Option<&mut CefStringList>) {
            let Some(urls) = icon_urls else { return };
            let urls: Vec<String> = std::mem::take(urls).into_iter().map(|u| u.to_string()).collect();
            emit(EngineEvent::FaviconUrls { view: self.view.id, urls });
        }

        fn on_fullscreen_mode_change(&self, _browser: Option<&mut Browser>, fullscreen: i32) {
            emit(EngineEvent::Fullscreen { view: self.view.id, on: fullscreen == 1 });
        }

        fn on_tooltip(&self, _browser: Option<&mut Browser>, text: Option<&mut CefString>) -> i32 {
            emit(EngineEvent::Tooltip { view: self.view.id, text: text.map(|t| t.to_string()).unwrap_or_default() });
            1
        }

        fn on_status_message(&self, _browser: Option<&mut Browser>, value: Option<&CefString>) {
            emit(EngineEvent::Status { view: self.view.id, text: opt_text(value) });
        }

        fn on_loading_progress_change(&self, _browser: Option<&mut Browser>, progress: f64) {
            emit(EngineEvent::Progress { view: self.view.id, progress });
        }

        fn on_auto_resize(&self, _browser: Option<&mut Browser>, new_size: Option<&Size>) -> i32 {
            if let Some(size) = new_size {
                emit(EngineEvent::AutoResize { view: self.view.id, width: size.width, height: size.height });
            }
            1
        }

        fn on_cursor_change(
            &self, _browser: Option<&mut Browser>, _cursor: ::std::os::raw::c_ulong, type_: CursorType, _info: Option<&CursorInfo>,
        ) -> i32 {
            emit(EngineEvent::Cursor { view: self.view.id, cursor: cursor(type_) });
            1
        }
    }
}

wrap_life_span_handler! {
    struct LifeSpan {
        view: View,
    }

    impl LifeSpanHandler {
        fn on_before_popup(
            &self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, _popup_id: i32, target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>, target_disposition: WindowOpenDisposition, user_gesture: i32,
            _popup_features: Option<&PopupFeatures>, window_info: Option<&mut WindowInfo>, client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>, _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut i32>,
        ) -> i32 {
            let url = opt_text(target_url);
            let page = self.view.current_url();
            if user_gesture == 0 && !services::get().sites.popups_allowed(&page) {
                emit(EngineEvent::PopupBlocked { view: self.view.id, url });
                return 1;
            }
            let (Some(info), Some(client), Some(settings)) = (window_info, client, settings) else { return 1 };
            // A real window with its opener: sign-in pop-ups depend on it.
            let popup = View::for_popup(&self.view);
            *info = popup.window_info();
            *client = Some(PrismClient::new(popup.clone()));
            *settings = browser_settings();
            let foreground = target_disposition != WindowOpenDisposition::NEW_BACKGROUND_TAB;
            emit(EngineEvent::Popup { opener: self.view.id, popup, foreground });
            0
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                self.view.attached(browser);
                emit(EngineEvent::Created { view: self.view.id });
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            self.view.detached();
        }
    }
}

wrap_load_handler! {
    struct Load {
        view: View,
    }

    impl LoadHandler {
        fn on_loading_state_change(&self, browser: Option<&mut Browser>, is_loading: i32, can_go_back: i32, can_go_forward: i32) {
            if is_loading == 0 {
                self.view.navigation_stopped();
            }
            let back = can_go_back == 1 && browser.is_some_and(|b| history::can_go_back(b));
            emit(EngineEvent::Loading {
                view: self.view.id, loading: is_loading == 1, back, forward: can_go_forward == 1,
            });
        }

        fn on_load_start(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, _transition: TransitionType) {
            let Some(frame) = frame else { return };
            let url = text(frame.url());
            if frame.is_main() == 1 {
                self.view.hold_frame();
                *lock(&self.view.upgraded_from) = None;
                self.view.drop_placeholder(&url);
            }
            // Anti-annoyance scriptlets must run in the page's own world, as early as possible.
            let page = self.view.current_url();
            let code = services::get().adblock.page_script(&url, if page.is_empty() { &url } else { &page });
            if !code.is_empty() {
                frame.execute_java_script(Some(&code.as_str().into()), None, 0);
            }
        }

        fn on_load_end(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, http_status_code: i32) {
            let Some(frame) = frame.filter(|f| f.is_main() == 1) else { return };
            let url = text(frame.url());
            // Error pages finish without having started.
            self.view.drop_placeholder(&url);
            emit(EngineEvent::Loaded { view: self.view.id, url, status: http_status_code });
        }

        fn on_load_error(
            &self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, error_code: Errorcode,
            _error_text: Option<&CefString>, failed_url: Option<&CefString>,
        ) {
            let Some(frame) = frame.filter(|f| f.is_main() == 1) else { return };
            let failed = opt_text(failed_url);
            let code = cef::sys::cef_errorcode_t::from(error_code) as i32;
            if !certs::is_certificate_error(code) {
                self.view.undo_upgrade(&failed, false);
                return;
            }
            // The https upgrade was already taken back in `on_certificate_error`.
            if lock(&self.view.undone_upgrade).take().as_deref() == Some(failed.as_str()) {
                return;
            }
            // Without a number, Chromium refused on its own (a site that insists on a valid
            // certificate): there is nothing to continue to.
            let id = certs::refused_for(self.view.id, &failed).unwrap_or_else(|| certs::refuse(self.view.id, &failed, code, None, String::new(), 0));
            frame.load_url(Some(&certs::page_address(id, &failed).as_str().into()));
        }
    }
}

impl View {
    /// The https version of a page failed: go back to http and remember the host.
    pub(super) fn undo_upgrade(&self, failed: &str, certificate: bool) {
        let Some(original) = lock(&self.upgraded_from).take() else { return };
        if services::host_of(&original) == services::host_of(failed) {
            if certificate {
                // The load error of this very address follows; it must not open the warning page.
                *lock(&self.undone_upgrade) = Some(failed.to_string());
            }
            services::get().sites.allow_http(&original);
            self.load(&original);
        }
    }
}

wrap_request_handler! {
    struct Requests {
        view: View,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, request: Option<&mut Request>,
            user_gesture: i32, is_redirect: i32,
        ) -> i32 {
            let (Some(frame), Some(request)) = (frame, request) else { return 0 };
            if frame.is_main() != 1 {
                return 0;
            }
            let url = text(request.url());
            let get = text(request.method()) == "GET";
            let path = url.split(['?', '#']).next().unwrap_or_default();
            if get && user_gesture == 1 && (path.ends_with(".user.js") || path.ends_with(".user.css")) {
                emit(EngineEvent::InstallScript { url });
                return 1;
            }
            if get && let Some(secure) = services::get().sites.upgrade(&url) {
                let looping = is_redirect == 1
                    && lock(&self.view.upgraded_from).as_deref().is_some_and(|u| services::host_of(u) == services::host_of(&url));
                if looping {
                    // The server itself sends https visitors back to http.
                    services::get().sites.allow_http(&url);
                    *lock(&self.view.upgraded_from) = None;
                    return 0;
                }
                *lock(&self.view.upgraded_from) = Some(url.clone());
                self.view.load(&secure);
                let view = self.view.clone();
                services::get().runtime.spawn(async move {
                    // A firewalled port 443 never answers; do not let the user wait for the TCP timeout.
                    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                    if lock(&view.upgraded_from).as_deref() == Some(url.as_str()) {
                        view.undo_upgrade(&url, false);
                    }
                });
                return 1;
            }
            0
        }

        fn on_open_urlfrom_tab(
            &self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, target_url: Option<&CefString>,
            target_disposition: WindowOpenDisposition, _user_gesture: i32,
        ) -> i32 {
            let foreground = match target_disposition {
                WindowOpenDisposition::NEW_BACKGROUND_TAB => false,
                WindowOpenDisposition::NEW_FOREGROUND_TAB | WindowOpenDisposition::NEW_WINDOW => true,
                _ => return 0,
            };
            emit(EngineEvent::OpenTab { opener: self.view.id, url: opt_text(target_url), foreground });
            1
        }

        fn resource_request_handler(
            &self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, request: Option<&mut Request>,
            _is_navigation: i32, _is_download: i32, request_initiator: Option<&CefString>, _disable_default_handling: Option<&mut i32>,
        ) -> Option<ResourceRequestHandler> {
            super::pages::bridge_requests(request, request_initiator).or_else(|| Some(Resources::new(self.view.clone())))
        }

        fn auth_credentials(
            &self, _browser: Option<&mut Browser>, _origin_url: Option<&CefString>, _is_proxy: i32, host: Option<&CefString>,
            port: i32, realm: Option<&CefString>, _scheme: Option<&CefString>, callback: Option<&mut AuthCallback>,
        ) -> i32 {
            let Some(callback) = callback else { return 0 };
            emit(EngineEvent::Ask {
                view: self.view.id,
                question: Question::Login { host: format!("{}:{port}", opt_text(host)), realm: opt_text(realm), callback: callback.clone() },
            });
            1
        }

        // Never accepts on its own: the load is cancelled, `on_load_error` shows the page that explains
        // it, and only a certificate the user chose to continue to (see `certs`) passes here.
        fn on_certificate_error(
            &self, _browser: Option<&mut Browser>, cert_error: Errorcode, request_url: Option<&CefString>,
            ssl_info: Option<&mut Sslinfo>, callback: Option<&mut Callback>,
        ) -> i32 {
            let Some(callback) = callback else { return 0 };
            let url = opt_text(request_url);
            let code = cef::sys::cef_errorcode_t::from(cert_error) as i32;
            if lock(&self.view.upgraded_from).is_some() {
                // Only Prism asked for https here; quietly return to what the user asked for.
                self.view.undo_upgrade(&url, true);
                return 0;
            }
            let details = ssl_info.and_then(|i| i.x509_certificate()).map(|c| certs::describe(&c));
            let fingerprint = details.as_ref().map(|d| d.sha256.clone()).unwrap_or_default();
            if certs::is_allowed(&url, &fingerprint) {
                callback.cont();
                return 1;
            }
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            certs::refuse(self.view.id, &url, code, details, fingerprint, now);
            0
        }

        fn on_render_process_terminated(
            &self, _browser: Option<&mut Browser>, _status: TerminationStatus, _error_code: i32, _error_string: Option<&CefString>,
        ) {
            emit(EngineEvent::Crashed { view: self.view.id });
        }
    }
}

fn request_type(kind: ResourceType) -> &'static str {
    match kind {
        ResourceType::MAIN_FRAME => "document",
        ResourceType::SUB_FRAME => "subdocument",
        ResourceType::STYLESHEET => "stylesheet",
        ResourceType::SCRIPT | ResourceType::WORKER | ResourceType::SHARED_WORKER | ResourceType::SERVICE_WORKER => "script",
        ResourceType::IMAGE | ResourceType::FAVICON => "image",
        ResourceType::FONT_RESOURCE => "font",
        ResourceType::MEDIA => "media",
        ResourceType::OBJECT | ResourceType::PLUGIN_RESOURCE => "object",
        ResourceType::XHR => "xmlhttprequest",
        ResourceType::PING => "ping",
        _ => "other",
    }
}

wrap_resource_request_handler! {
    struct Resources {
        view: View,
    }

    impl ResourceRequestHandler {
        // CEF's IO thread, for every request of the page.
        fn on_before_resource_load(
            &self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            let Some(request) = request else { return ReturnValue::CONTINUE };
            let services = services::get();
            if services.config().privacy.do_not_track {
                request.set_header_by_name(Some(&"DNT".into()), Some(&"1".into()), 1);
                request.set_header_by_name(Some(&"Sec-GPC".into()), Some(&"1".into()), 1);
            }
            let kind = request.resource_type();
            if kind == ResourceType::MAIN_FRAME || kind == ResourceType::SUB_FRAME {
                services.downloads.saw_request(&text(request.url()), text(request.referrer_url()));
            }
            if kind == ResourceType::MAIN_FRAME {
                return ReturnValue::CONTINUE;
            }
            let url = text(request.url());
            let page = lock(&self.view.url).clone();
            if services.adblock.blocks(&url, &page, request_type(kind)) {
                self.view.blocked.fetch_add(1, Ordering::Relaxed);
                services.adblock.count_blocked();
                return ReturnValue::CANCEL;
            }
            ReturnValue::CONTINUE
        }

        fn on_protocol_execution(
            &self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, request: Option<&mut Request>,
            allow_os_execution: Option<&mut i32>,
        ) {
            // mailto:, magnet: … go to the desktop through Prism, never silently through Chromium.
            if let Some(allow) = allow_os_execution {
                *allow = 0;
            }
            if let Some(request) = request {
                emit(EngineEvent::OpenExternal { view: self.view.id, url: text(request.url()) });
            }
        }
    }
}

wrap_context_menu_handler! {
    struct Menus {
        view: View,
    }

    impl ContextMenuHandler {
        fn run_context_menu(
            &self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, params: Option<&mut ContextMenuParams>,
            _model: Option<&mut MenuModel>, callback: Option<&mut RunContextMenuCallback>,
        ) -> i32 {
            let (Some(params), Some(callback)) = (params, callback) else { return 0 };
            let mut suggestions = CefStringList::default();
            params.dictionary_suggestions(Some(&mut suggestions));
            let source = text(params.source_url());
            let image = params.has_image_contents() == 1;
            let context = MenuContext {
                x: params.xcoord(),
                y: params.ycoord(),
                link: text(params.link_url()),
                media: if image { String::new() } else { source.clone() },
                image: if image { source } else { String::new() },
                selection: text(params.selection_text()),
                editable: params.is_editable() == 1,
                misspelled: text(params.misspelled_word()),
                suggestions: suggestions.into_iter().map(|s| s.to_string()).take(4).collect(),
            };
            // Prism draws the menu and runs the commands itself.
            callback.cancel();
            emit(EngineEvent::Menu { view: self.view.id, context: Box::new(context) });
            1
        }
    }
}

wrap_jsdialog_handler! {
    struct Dialogs {
        view: View,
    }

    impl JsdialogHandler {
        fn on_jsdialog(
            &self, _browser: Option<&mut Browser>, origin_url: Option<&CefString>, dialog_type: JsdialogType,
            message_text: Option<&CefString>, default_prompt_text: Option<&CefString>, callback: Option<&mut JsdialogCallback>,
            _suppress_message: Option<&mut i32>,
        ) -> i32 {
            let Some(callback) = callback else { return 0 };
            let kind = match dialog_type {
                JsdialogType::CONFIRM => DialogKind::Confirm,
                JsdialogType::PROMPT => DialogKind::Prompt,
                _ => DialogKind::Alert,
            };
            emit(EngineEvent::Ask {
                view: self.view.id,
                question: Question::Dialog {
                    kind,
                    origin: services::host_of(&opt_text(origin_url)),
                    message: opt_text(message_text),
                    default: opt_text(default_prompt_text),
                    callback: callback.clone(),
                },
            });
            1
        }

        fn on_before_unload_dialog(
            &self, _browser: Option<&mut Browser>, _message_text: Option<&CefString>, _is_reload: i32,
            callback: Option<&mut JsdialogCallback>,
        ) -> i32 {
            let Some(callback) = callback else { return 0 };
            emit(EngineEvent::Ask {
                view: self.view.id,
                question: Question::Dialog {
                    kind: DialogKind::LeavePage,
                    origin: services::host_of(&self.view.current_url()),
                    message: "Changes you made may not be saved.".into(),
                    default: String::new(),
                    callback: callback.clone(),
                },
            });
            1
        }

        fn on_reset_dialog_state(&self, _browser: Option<&mut Browser>) {
            emit(EngineEvent::Unask { view: self.view.id });
        }
    }
}

wrap_dialog_handler! {
    struct Files;

    impl DialogHandler {
        fn on_file_dialog(
            &self, _browser: Option<&mut Browser>, mode: FileDialogMode, title: Option<&CefString>,
            default_file_path: Option<&CefString>, accept_filters: Option<&mut CefStringList>,
            accept_extensions: Option<&mut CefStringList>, _accept_descriptions: Option<&mut CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> i32 {
            let Some(callback) = callback.cloned() else { return 0 };
            let title = opt_text(title);
            let suggested = PathBuf::from(opt_text(default_file_path));
            let list = |l: Option<&mut CefStringList>| -> Vec<String> {
                l.map(std::mem::take).unwrap_or_default().into_iter().map(|s| s.to_string()).collect()
            };
            let filters = list(accept_filters);
            // "jpg;jpeg" per accepted type.
            let mut extensions: Vec<String> =
                list(accept_extensions).iter().flat_map(|e| e.split(';')).map(|e| e.trim_start_matches('.').to_string()).collect();
            extensions.extend(filters.iter().filter_map(|f| f.strip_prefix('.').map(String::from)));
            extensions.retain(|e| !e.is_empty());
            extensions.dedup();
            services::get().runtime.spawn(async move {
                let mut dialog = rfd::AsyncFileDialog::new();
                if !title.is_empty() {
                    dialog = dialog.set_title(title);
                }
                if !extensions.is_empty() {
                    dialog = dialog.add_filter("Accepted files", &extensions).add_filter("All files", &["*"]);
                }
                let chosen: Vec<PathBuf> = match mode {
                    FileDialogMode::OPEN_MULTIPLE => {
                        dialog.pick_files().await.unwrap_or_default().iter().map(|f| f.path().to_path_buf()).collect()
                    }
                    FileDialogMode::OPEN_FOLDER => dialog.pick_folder().await.iter().map(|f| f.path().to_path_buf()).collect(),
                    FileDialogMode::SAVE => {
                        let name = suggested.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        dialog.set_file_name(name).save_file().await.iter().map(|f| f.path().to_path_buf()).collect()
                    }
                    _ => dialog.pick_file().await.iter().map(|f| f.path().to_path_buf()).collect(),
                };
                if chosen.is_empty() {
                    callback.cancel();
                } else {
                    let mut paths = CefStringList::default();
                    for path in chosen {
                        paths.append(&path.to_string_lossy());
                    }
                    callback.cont(Some(&mut paths));
                }
            });
            1
        }
    }
}

wrap_find_handler! {
    struct Find {
        view: View,
    }

    impl FindHandler {
        fn on_find_result(
            &self, _browser: Option<&mut Browser>, _identifier: i32, count: i32, _selection_rect: Option<&Rect>,
            active_match_ordinal: i32, _final_update: i32,
        ) {
            emit(EngineEvent::Found { view: self.view.id, count, current: active_match_ordinal });
        }
    }
}

/// Chromium permission bits and what they mean to a person.
const PERMISSIONS: &[(u32, &str)] = &[
    (1 << 4, "read the clipboard"),
    (1 << 8, "know your location"),
    (1 << 11, "know when you are away"),
    (1 << 13, "use MIDI devices"),
    (1 << 14, "download several files"),
    (1 << 15, "show notifications"),
    (1 << 19, "open links of a certain type"),
    (1 << 20, "use cookies while embedded in other sites"),
    (1 << 5, "use cookies while embedded in other sites"),
    (1 << 7, "see your installed fonts"),
    (1 << 23, "place windows on your screens"),
    (1 << 24, "edit files you choose"),
    (1 << 25, "reach devices on your local network"),
    (1 << 26, "reach devices on your local network"),
    (1 << 27, "reach programs on this computer"),
    (1 << 28, "use motion sensors"),
];
/// Harmless in a desktop browser: keyboard and pointer lock are undone with Esc.
const ALWAYS_ALLOWED: u32 = (1 << 16) | (1 << 17) | (1 << 18);

fn describe(requested: u32) -> Vec<&'static str> {
    let mut what: Vec<&'static str> = PERMISSIONS.iter().filter(|(bit, _)| requested & bit != 0).map(|(_, text)| *text).collect();
    what.dedup();
    what
}

wrap_permission_handler! {
    struct Permissions {
        view: View,
    }

    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, requesting_origin: Option<&CefString>,
            requested_permissions: u32, callback: Option<&mut MediaAccessCallback>,
        ) -> i32 {
            let Some(callback) = callback else { return 0 };
            let origin = opt_text(requesting_origin);
            let microphone = requested_permissions & 0b0101 != 0;
            let camera = requested_permissions & 0b1010 != 0;
            match services::get().sites.media_choice(&origin, camera, microphone) {
                Some(true) => callback.cont(requested_permissions),
                Some(false) => callback.cancel(),
                None => emit(EngineEvent::Ask {
                    view: self.view.id,
                    question: Question::Media { origin, camera, microphone, requested: requested_permissions, callback: callback.clone() },
                }),
            }
            1
        }

        fn on_show_permission_prompt(
            &self, _browser: Option<&mut Browser>, _prompt_id: u64, requesting_origin: Option<&CefString>,
            requested_permissions: u32, callback: Option<&mut PermissionPromptCallback>,
        ) -> i32 {
            let Some(callback) = callback else { return 0 };
            if requested_permissions & !ALWAYS_ALLOWED == 0 {
                callback.cont(PermissionRequestResult::ACCEPT);
                return 1;
            }
            let what = describe(requested_permissions);
            if what.is_empty() {
                callback.cont(PermissionRequestResult::DISMISS);
                return 1;
            }
            emit(EngineEvent::Ask {
                view: self.view.id,
                question: Question::Permission { origin: services::host_of(&opt_text(requesting_origin)), what, callback: callback.clone() },
            });
            1
        }

        fn on_dismiss_permission_prompt(&self, _browser: Option<&mut Browser>, _prompt_id: u64, _result: PermissionRequestResult) {
            emit(EngineEvent::Unask { view: self.view.id });
        }
    }
}

wrap_download_handler! {
    struct Downloads;

    impl DownloadHandler {
        fn can_download(&self, _browser: Option<&mut Browser>, url: Option<&CefString>, method: Option<&CefString>) -> i32 {
            services::get().downloads.saw_method(&opt_text(url), &opt_text(method));
            1
        }

        fn on_before_download(
            &self, browser: Option<&mut Browser>, download_item: Option<&mut DownloadItem>, suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> i32 {
            let (Some(item), Some(callback)) = (download_item, callback) else { return 0 };
            let page = browser.and_then(|b| b.main_frame()).map(|f| text(f.url())).unwrap_or_default();
            services::get().downloads.begin(item, &opt_text(suggested_name), &page, callback);
            1
        }

        fn on_download_updated(
            &self, _browser: Option<&mut Browser>, download_item: Option<&mut DownloadItem>, callback: Option<&mut DownloadItemCallback>,
        ) {
            if let (Some(item), Some(callback)) = (download_item, callback) {
                services::get().downloads.updated(item, callback);
                emit(EngineEvent::DownloadsChanged);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_are_described_once() {
        assert_eq!(describe(1 << 15), ["show notifications"]);
        assert_eq!(describe((1 << 25) | (1 << 26)), ["reach devices on your local network"]);
        assert!(describe(ALWAYS_ALLOWED).is_empty());
    }

    #[test]
    fn request_types_match_the_filter_syntax() {
        assert_eq!(request_type(ResourceType::SUB_FRAME), "subdocument");
        assert_eq!(request_type(ResourceType::XHR), "xmlhttprequest");
    }
}
