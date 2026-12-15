//! The UI-thread controller: owns the configuration, database, web engine,
//! hybrid router and download manager, and keeps the Slint window in step.
//!
//! Threading model:
//! * **UI thread** runs the Slint event loop. A 16 ms Slint timer advances
//!   GTK's main loop, drains engine events and keeps the webview glued under
//!   the chrome. [`App`] lives here, in a thread-local.
//! * **tokio runtime** performs network I/O, scans, file dialogs and `pkexec`
//!   subprocesses; results come back through [`post`].
//!
//! Webview visibility coordinator: WebKitGTK is a native X11 child window,
//! which always stacks above anything Slint draws. Every tick the active
//! webview is mapped only while `AppWindow.overlay-open` is false (the
//! full-page Settings, Library and Extensions views), and remapped + repainted the moment
//! they close. Floating popovers (Downloads, menu, Site Info, autocomplete)
//! never unmap the page: they are drawn in a separate window stacked above
//! it, see [`popover`].

mod actions;
mod container;
mod extensions;
mod filters;
mod library;
mod newtab;
mod palette;
pub mod popover;
mod settings;
mod wiring;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::runtime::Handle;
use webkit2gtk::PermissionRequestExt;
use wry::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

use crate::browser::downloads::DownloadManager;
use crate::browser::engine::{Engine, EngineEvent, EngineFlags, EngineOptions, Viewport, origin_of};
use crate::browser::extensions::UserContent;
use crate::browser::extensions::store::ExtensionStore;
use crate::browser::hybrid_router::HybridRouter;
use crate::config::{Config, StartupMode, ThemeMode};
use crate::storage::db::{Database, DownloadState, format_relative};
use crate::system::deps::DepReport;
use crate::system::desktop;
use crate::system::updater::{InstallKind, ReleaseInfo};
use crate::{AppWindow, BookmarkRow, Cli, DownloadRow, DownloadsState, PopoverWindow, Suggestion, TabData, Theme};

pub use wiring::wire;

const CONFIG_SAVE_DELAY: Duration = Duration::from_millis(800);

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

pub fn install(app: Rc<App>) {
    APP.with(|slot| *slot.borrow_mut() = Some(app));
}

pub fn uninstall() -> Option<Rc<App>> {
    APP.with(|slot| slot.borrow_mut().take())
}

/// Run pending GTK/WebKit work for at most `budget`. Holds no `App` borrow:
/// wry callbacks fire in here and only push onto the engine's event queue.
pub fn pump_gtk(budget: Duration) {
    let start = Instant::now();
    while gtk::events_pending() && start.elapsed() < budget {
        gtk::main_iteration_do(false);
    }
}

pub fn with_app(f: impl FnOnce(&Rc<App>)) {
    let app = APP.with(|slot| slot.borrow().clone());
    if let Some(app) = app {
        f(&app);
    }
}

/// Run `f` on the UI thread with the app and window. Safe to call from any thread.
pub fn post(f: impl FnOnce(&Rc<App>, &AppWindow) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        with_app(|app| {
            if let Some(ui) = app.ui.upgrade() {
                f(app, &ui);
            }
        })
    });
}

/// What the banner's action button does.
#[derive(Debug, Clone)]
enum BannerAction {
    OpenInContainer { tab: i32, url: String },
    AllowNotifications { origin: String },
    TryHttps { tab: i32, url: String },
    ShowDownloads,
    OpenSystemSettings,
    /// Let a userscript's `GM_xmlhttpRequest` reach `host`.
    ApproveConnect { ext_id: i64, host: String },
    ReloadTab { tab: i32 },
    /// Close the container so it restarts with the new extension set.
    RestartContainer,
}

pub struct App {
    pub ui: slint::Weak<AppWindow>,
    /// Floating popovers, drawn above the page (see [`popover`]).
    popover: PopoverWindow,
    /// `popover-kind` the popover window currently shows (0 = hidden).
    popover_shown: Cell<i32>,
    popover_position: Cell<Option<slint::PhysicalPosition>>,
    /// The main window lost keyboard focus (set from a winit event, handled in `tick`).
    window_blurred: Cell<bool>,
    rt: Handle,
    config: RefCell<Config>,
    /// When set, the config is saved once this instant passes (debounced).
    config_save_at: Cell<Option<Instant>>,
    db: Database,
    engine: RefCell<Engine>,
    router: RefCell<HybridRouter>,
    flags: Rc<EngineFlags>,
    downloads: RefCell<DownloadManager>,
    tabs_model: Rc<VecModel<TabData>>,
    suggestions: Rc<VecModel<Suggestion>>,
    bookmarks_bar: Rc<VecModel<BookmarkRow>>,
    downloads_model: Rc<VecModel<DownloadRow>>,
    /// Tabs requested before the native window existed (or by `window.open`).
    pending_tabs: RefCell<Vec<Option<String>>>,
    engine_failed: Cell<bool>,
    started: Instant,
    ticks: Cell<u64>,
    banner_until: Cell<Option<Instant>>,
    banner_action: RefCell<Option<BannerAction>>,
    overlay_was_open: Cell<bool>,
    /// `--dark` / `--light` override the configured theme for this session.
    theme_override: Option<bool>,
    disable_gpu: bool,
    no_content_filter: bool,
    system_dark: Cell<Option<bool>>,
    /// The New Tab background-image dialog is open.
    wallpaper_dialog_open: Cell<bool>,
    /// The last weather result (disk cache, then network) and a fetch in flight.
    weather_cache: RefCell<Option<crate::system::weather::Cache>>,
    weather_fetching: Cell<bool>,
    /// New Tab tile icons: hosts being fetched, fetch permits, decoded icons.
    favicon_inflight: RefCell<std::collections::HashSet<String>>,
    favicon_permits: std::sync::Arc<tokio::sync::Semaphore>,
    icon_memo: RefCell<std::collections::HashMap<String, String>>,
    /// Origin shown in the Site Info popover.
    site_origin: RefCell<String>,
    session_dirty: Cell<bool>,
    deps_report: RefCell<Option<DepReport>>,
    first_scan: Cell<bool>,
    install_kind: RefCell<Option<InstallKind>>,
    release: RefCell<Option<ReleaseInfo>>,
    /// Userscripts and user styles (see [`extensions`]).
    ext: extensions::ExtensionsCtl,
    /// Compiled filter lists (see [`filters`]).
    filters: filters::FiltersCtl,
    /// Unpacked extensions for the compatibility container (see [`container`]).
    container: container::ContainerCtl,
}

impl App {
    pub fn new(ui: &AppWindow, popover: PopoverWindow, cli: &Cli, rt: Handle, db: Database) -> Rc<Self> {
        let config = Config::load();
        let router = HybridRouter::new(&config.hybrid);
        let flags = Rc::new(EngineFlags::default());
        flags.adblock.set(config.privacy.adblock_enabled && !cli.no_content_filter);
        flags.https_only.set(config.privacy.https_only);
        flags.runtime_available.set(router.runtime().is_some());
        flags.prompt_handoff.set(config.hybrid.prompt_before_handoff);
        flags.intercept_user_content.set(config.extensions.install_from_web);

        let theme_override = if cli.light {
            Some(false)
        } else if cli.dark {
            Some(true)
        } else {
            None
        };
        let system_dark = if config.appearance.theme_mode == ThemeMode::System { desktop::prefers_dark() } else { None };

        let downloads = DownloadManager::new(&db, config.downloads.download_dir.clone(), config.downloads.ask_where_to_save);
        let options = engine_options(&config, cli.disable_gpu);
        // Loaded before the first tab opens, so restored tabs get their scripts.
        let user_content = UserContent::default();
        let store = ExtensionStore::load(&db, ExtensionStore::default_dir());
        let engine = Engine::new(
            options,
            newtab::newtab_look(&config),
            router.rules(),
            flags.clone(),
            downloads.policy.clone(),
            user_content.clone(),
        );

        let tabs_model = Rc::new(VecModel::<TabData>::default());
        let suggestions = Rc::new(VecModel::<Suggestion>::default());
        let bookmarks_bar = Rc::new(VecModel::<BookmarkRow>::default());
        let downloads_model = Rc::new(VecModel::<DownloadRow>::default());
        ui.set_tabs(ModelRc::from(tabs_model.clone()));
        ui.set_suggestions(ModelRc::from(suggestions.clone()));
        ui.set_bookmarks_bar(ModelRc::from(bookmarks_bar.clone()));
        // Globals are per window: both windows show the same models.
        ui.global::<DownloadsState>().set_items(ModelRc::from(downloads_model.clone()));
        popover.global::<DownloadsState>().set_items(ModelRc::from(downloads_model.clone()));
        popover.set_suggestions(ModelRc::from(suggestions.clone()));

        let pending = startup_tabs(&config, cli.url.as_deref());

        Rc::new(Self {
            ui: ui.as_weak(),
            popover,
            popover_shown: Cell::new(0),
            popover_position: Cell::new(None),
            window_blurred: Cell::new(false),
            rt,
            config: RefCell::new(config),
            config_save_at: Cell::new(None),
            db,
            engine: RefCell::new(engine),
            router: RefCell::new(router),
            flags,
            downloads: RefCell::new(downloads),
            tabs_model,
            suggestions,
            bookmarks_bar,
            downloads_model,
            pending_tabs: RefCell::new(pending),
            engine_failed: Cell::new(false),
            started: Instant::now(),
            ticks: Cell::new(0),
            banner_until: Cell::new(None),
            banner_action: RefCell::new(None),
            overlay_was_open: Cell::new(false),
            theme_override,
            disable_gpu: cli.disable_gpu,
            no_content_filter: cli.no_content_filter,
            system_dark: Cell::new(system_dark),
            wallpaper_dialog_open: Cell::new(false),
            weather_cache: RefCell::new(None),
            weather_fetching: Cell::new(false),
            favicon_inflight: RefCell::default(),
            favicon_permits: std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
            icon_memo: RefCell::default(),
            site_origin: RefCell::new(String::new()),
            session_dirty: Cell::new(false),
            deps_report: RefCell::new(None),
            first_scan: Cell::new(true),
            install_kind: RefCell::new(None),
            release: RefCell::new(None),
            ext: extensions::ExtensionsCtl::new(store, user_content),
            filters: filters::FiltersCtl::new(ExtensionStore::default_dir().join("filters")),
            container: container::ContainerCtl::default(),
        })
    }

    pub fn initialise(self: &Rc<Self>, ui: &AppWindow, cli: &Cli) {
        self.apply_appearance(ui);
        // Before the first tab is created (on the first tick).
        self.load_saved_wallpaper();
        self.refresh_newtab_sites();
        self.refresh_weather(false);
        self.apply_chrome_prefs(ui);
        self.populate_settings(ui);
        self.rebuild_user_content();
        self.refresh_extensions();
        self.filters_init();
        self.container_sync_dirs(false);
        self.refresh_bookmarks_bar();
        self.sync_downloads();
        ui.set_container_available(self.flags.runtime_available.get());
        self.start_dependency_scan();
        if cli.no_update_check {
            self.set_update_status("Automatic update check disabled (--no-update-check).");
            self.detect_install_kind_only();
        } else {
            self.start_update_check();
        }
    }

    // ---------------- Configuration ----------------

    /// Change the configuration and schedule a (debounced, atomic) save.
    fn update_config(&self, f: impl FnOnce(&mut Config)) {
        f(&mut self.config.borrow_mut());
        self.config_save_at.set(Some(Instant::now() + CONFIG_SAVE_DELAY));
    }

    fn save_config_now(&self) {
        self.config_save_at.set(None);
        if let Err(err) = self.config.borrow().save() {
            eprintln!("prism: could not save {}: {err:#}", Config::path().display());
            self.banner(&format!("Could not save settings: {err:#}"), true, Some(8));
        }
    }

    fn is_dark(&self) -> bool {
        resolve_dark(self.theme_override, self.config.borrow().appearance.theme_mode, self.system_dark.get())
    }

    fn current_engine_options(&self) -> EngineOptions {
        engine_options(&self.config.borrow(), self.disable_gpu)
    }

    /// Theme mode + accent → Slint theme, std-widgets palette, GTK (so pages
    /// see the right `prefers-color-scheme`).
    fn apply_appearance(&self, ui: &AppWindow) {
        let dark = self.is_dark();
        let (light, dark_accent) = palette::from_seed(&self.config.borrow().appearance.accent_hex);
        // Each window has its own `Theme` global.
        for theme in [ui.global::<Theme>(), self.popover.global::<Theme>()] {
            theme.set_dark(dark);
            theme.set_light_primary(light.primary);
            theme.set_light_on_primary(light.on_primary);
            theme.set_light_primary_container(light.primary_container);
            theme.set_light_on_primary_container(light.on_primary_container);
            theme.set_light_secondary_container(light.secondary_container);
            theme.set_light_on_secondary_container(light.on_secondary_container);
            theme.set_dark_primary(dark_accent.primary);
            theme.set_dark_on_primary(dark_accent.on_primary);
            theme.set_dark_primary_container(dark_accent.primary_container);
            theme.set_dark_on_primary_container(dark_accent.on_primary_container);
            theme.set_dark_secondary_container(dark_accent.secondary_container);
            theme.set_dark_on_secondary_container(dark_accent.on_secondary_container);
        }
        if let Some(settings) = gtk::Settings::default() {
            use gtk::prelude::GtkSettingsExt;
            settings.set_gtk_application_prefer_dark_theme(dark);
        }
        // The New Tab page uses the accent too.
        self.push_newtab_look();
    }

    fn apply_chrome_prefs(&self, ui: &AppWindow) {
        let config = self.config.borrow();
        ui.set_show_home_button(config.general.show_home_button);
        ui.set_show_bookmarks_bar(config.general.show_bookmarks_bar);
        ui.set_compact(config.appearance.compact_tabs);
    }

    // ---------------- Frame tick ----------------

    pub fn tick(self: &Rc<Self>) {
        // 1. GTK/WebKit advance on their own timer (`pump_gtk`, see main.rs).
        let Some(ui) = self.ui.upgrade() else { return };
        let n = self.ticks.get() + 1;
        self.ticks.set(n);

        // 2. Create pending tabs once the X11 window exists.
        self.open_pending_tabs(&ui);

        // 3. Apply engine events.
        let events = self.engine.borrow().drain_events();
        if !events.is_empty() {
            for event in events {
                self.handle_engine_event(&ui, event);
            }
            self.sync_tabs(&ui);
        }

        // 4. Webview visibility coordinator: keep the active webview exactly
        //    under the chrome, and unmapped while a full-page view is open.
        let overlay = ui.get_overlay_open();
        let window = ui.window();
        let scale = window.scale_factor();
        let size = window.size();
        let chrome = (ui.get_chrome_height() * scale).round().max(0.0) as u32;
        let viewport = Viewport { x: 0, y: chrome as i32, width: size.width, height: size.height.saturating_sub(chrome) };
        let remapped = self.engine.borrow_mut().layout(viewport, overlay);
        if remapped {
            // Let WebKit paint the remapped view in this frame, not the next.
            pump_gtk(Duration::from_millis(4));
        }
        if self.overlay_was_open.replace(overlay) && !overlay {
            // The last overlay just closed: the view was remapped (and
            // repainted by `layout`); hand it keyboard focus back unless the
            // user is typing in the chrome.
            if !ui.get_omnibox_focused() && !ui.get_show_find() {
                self.engine.borrow().focus_page();
            }
        }

        // 4b. Floating popovers: losing focus (Alt+Tab, another app clicked)
        //     closes them; then show/move/hide the popover window. When one
        //     closes inside Prism, the page gets keyboard focus back.
        let blurred = self.window_blurred.take();
        if blurred && ui.get_popover_kind() != 0 {
            self.close_popovers(&ui);
        }
        if self.sync_popover(&ui) && !blurred && !overlay && !ui.get_omnibox_focused() && !ui.get_show_find() {
            self.engine.borrow().focus_page();
        }

        // 5. Four times a second: download progress and speed.
        if n % 15 == 0 && self.downloads.borrow_mut().poll(&self.db) {
            self.sync_downloads();
        }

        // 6. Twice a second: reap container processes, expire the banner, save settings.
        if n % 30 == 0 {
            let ended = self.router.borrow_mut().poll();
            if !ended.is_empty() {
                self.sync_tabs(&ui);
            }
            if let Some(until) = self.banner_until.get() {
                if Instant::now() >= until {
                    self.clear_banner(&ui);
                }
            }
            if self.config_save_at.get().is_some_and(|at| Instant::now() >= at) {
                self.save_config_now();
            }
            self.extensions_tick();
            self.filters_tick();
        }

        // 7. Every 5 s: follow the desktop's dark/light preference, persist the session.
        if n % 300 == 0 {
            if self.theme_override.is_none() && self.config.borrow().appearance.theme_mode == ThemeMode::System {
                // Synchronous D-Bus (up to 2 × 500 ms): keep it off the UI thread.
                self.rt.spawn(async move {
                    let Ok(system) = tokio::task::spawn_blocking(desktop::prefers_dark).await else { return };
                    post(move |app, ui| {
                        if system.is_some() && system != app.system_dark.get() {
                            app.system_dark.set(system);
                            app.apply_appearance(ui);
                        }
                    });
                });
            }
            if self.session_dirty.replace(false) {
                self.save_session();
            }
        }
    }

    fn open_pending_tabs(&self, ui: &AppWindow) {
        if self.pending_tabs.borrow().is_empty() || self.engine_failed.get() {
            return;
        }
        let handle = ui.window().window_handle();
        match handle.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Xlib(_)) | Ok(RawWindowHandle::Xcb(_)) => {}
            Ok(other) => {
                self.engine_failed.set(true);
                ui.set_engine_message(format!("Unsupported window system for embedding WebKitGTK: {other:?}").into());
                return;
            }
            Err(_) => {
                // Window not mapped yet; retry next tick, but not forever.
                if self.started.elapsed() > Duration::from_secs(10) {
                    self.engine_failed.set(true);
                    ui.set_engine_message("The native window never became available.".into());
                }
                return;
            }
        }
        if let Some(xid) = popover::x11_window_id(ui.window()) {
            self.engine.borrow_mut().set_chrome_window(xid);
        }
        // winit's connection exists now: route X errors before WebKit creates GL surfaces.
        if let Ok(RawDisplayHandle::Xlib(xlib)) = handle.display_handle().map(|d| d.as_raw()) {
            if let Some(display) = xlib.display {
                crate::browser::x11_errors::set_winit_display(display.as_ptr());
            }
        }
        let requests: Vec<Option<String>> = self.pending_tabs.borrow_mut().drain(..).collect();
        if requests.iter().any(Option::is_none) {
            // A New Tab is about to open: show up-to-date tiles and weather.
            self.refresh_newtab_sites();
            self.refresh_weather(false);
        }
        for url in requests {
            let result = self.engine.borrow_mut().open_tab(&handle, url.as_deref());
            match result {
                Ok(id) => {
                    if let Some(url) = &url {
                        self.apply_site_permissions(id, url);
                    }
                }
                Err(err) => {
                    self.engine_failed.set(true);
                    ui.set_engine_message(format!("WebKitGTK failed to start: {err:#}").into());
                    self.banner(&format!("Web engine error: {err:#}"), true, None);
                    break;
                }
            }
            ui.set_engine_message("Loading…".into());
        }
        self.session_dirty.set(true);
        self.sync_tabs(ui);
    }

    fn handle_engine_event(&self, ui: &AppWindow, event: EngineEvent) {
        match event {
            EngineEvent::TitleChanged { tab, title } => {
                let url = {
                    let mut engine = self.engine.borrow_mut();
                    let Some(t) = engine.tab_mut(tab) else { return };
                    t.title = title.clone();
                    t.url.clone()
                };
                if is_web(&url) && !title.trim().is_empty() {
                    let _ = self.db.update_title(&url, title.trim());
                }
            }
            EngineEvent::LoadStarted { tab, url } | EngineEvent::LoadFinished { tab, url }
                if url.starts_with("about:") && self.engine.borrow().tab(tab).is_some_and(|t| t.url.is_empty()) =>
            {
                // Start page: keep the omnibox empty.
                if let Some(t) = self.engine.borrow_mut().tab_mut(tab) {
                    t.loading = false;
                }
            }
            EngineEvent::LoadStarted { tab, url } => {
                if let Some(t) = self.engine.borrow_mut().tab_mut(tab) {
                    t.loading = true;
                    t.url = url.clone();
                }
                // Before the page's subresources: blocking follows the site's pause state.
                let paused = self.flags.filters_paused_for(&url);
                self.engine.borrow_mut().set_filters_paused(tab, paused);
                self.menus_page_changed(tab);
                self.apply_site_permissions(tab, &url);
                if self.engine.borrow().active_id() == Some(tab) {
                    ui.set_find_current(0);
                    ui.set_find_total(0);
                    ui.set_show_site_info(false);
                }
            }
            EngineEvent::LoadFinished { tab, url } => {
                let title = {
                    let mut engine = self.engine.borrow_mut();
                    let Some(t) = engine.tab_mut(tab) else { return };
                    t.loading = false;
                    t.url = url.clone();
                    t.title.clone()
                };
                if is_web(&url) {
                    if let Err(err) = self.db.record_visit(&url, title.trim()) {
                        eprintln!("prism: could not record history: {err:#}");
                    }
                }
                self.session_dirty.set(true);
            }
            EngineEvent::Handoff { tab, url, reason } => self.hand_off(ui, tab, &url, reason),
            EngineEvent::HandoffSuggested { tab, url, rule } => {
                if !self.router.borrow().is_active(tab) {
                    self.banner_with_action(
                        &format!("{rule} may need DRM or WebHID, which WebKitGTK lacks."),
                        "Open in container",
                        BannerAction::OpenInContainer { tab, url },
                        Some(20),
                    );
                }
            }
            EngineEvent::HandoffUnavailable { rule } => self.banner_with_action(
                &format!("{rule} needs a Chromium-based browser for DRM/WebHID, and none is installed."),
                "Set up",
                BannerAction::OpenSystemSettings,
                Some(15),
            ),
            EngineEvent::InsecureBlocked { tab, url } => self.insecure_blocked(tab, &url),
            EngineEvent::Blocked { url } => {
                if cfg!(debug_assertions) {
                    eprintln!("prism: content filter blocked {url}");
                }
            }
            EngineEvent::OpenInNewTab { url } => self.pending_tabs.borrow_mut().push(Some(url)),
            EngineEvent::Shortcut { action } => {
                // The key was pressed inside the page: take focus back first
                // so the omnibox / find bar can receive the following keys.
                if action == "escape" {
                    if ui.get_popover_kind() != 0 {
                        self.close_popovers(ui);
                    } else if ui.get_show_find() {
                        self.close_find(ui);
                    }
                    return;
                }
                self.engine.borrow().focus_chrome();
                self.shortcut(ui, &action);
            }
            EngineEvent::FindResult { tab, current, total } => {
                if self.engine.borrow().active_id() == Some(tab) {
                    ui.set_find_current(current);
                    ui.set_find_total(total);
                }
            }
            // A click in the page is a click outside any open popover, and
            // moves focus out of the omnibox.
            EngineEvent::PagePointerDown => {
                if ui.get_popover_kind() != 0 {
                    self.close_popovers(ui);
                }
                self.clear_omnibox_focus(ui);
            }
            EngineEvent::NewTab { tab, action } => self.newtab_action(tab, action),
            EngineEvent::WebkitDownload(download) => self.downloads.borrow_mut().webkit_started(download),
            EngineEvent::DownloadStarted { url, path } => {
                self.downloads.borrow_mut().started(&self.db, &url, &path);
                self.sync_downloads();
            }
            EngineEvent::DownloadAsk { url, filename } => self.ask_where_to_save(url, filename),
            EngineEvent::DownloadFinished { url, path, success } => {
                let finished = self.downloads.borrow_mut().completed(&self.db, &url, path.as_deref(), success);
                if let Some(name) = finished {
                    self.banner_with_action(&format!("Downloaded {name}"), "Show", BannerAction::ShowDownloads, Some(6));
                }
                self.sync_downloads();
            }
            EngineEvent::Extension { tab, ext_id, body, reply } => self.gm_message(tab, ext_id, body, reply),
            EngineEvent::InstallRequest { url } => self.extensions_install_request(url),
            EngineEvent::NotificationRequest { tab, origin, request } => {
                let allowed = self.db.permissions(&origin).map(|p| p.notifications).unwrap_or(false);
                if allowed {
                    request.allow();
                } else {
                    request.deny();
                    // Only interrupt for the page the user is looking at.
                    if self.engine.borrow().active_id() != Some(tab) {
                        return;
                    }
                    let host = url::Url::parse(&origin).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or(origin.clone());
                    self.banner_with_action(
                        &format!("Notifications from {host} were blocked."),
                        "Allow",
                        BannerAction::AllowNotifications { origin },
                        Some(12),
                    );
                }
            }
        }
    }

    /// Per-site autoplay preference, applied before the page starts playing.
    fn apply_site_permissions(&self, tab: i32, url: &str) {
        if !is_web(url) {
            return;
        }
        let perms = self.db.permissions(&origin_of(url)).unwrap_or_default();
        self.engine.borrow().set_autoplay(tab, perms.autoplay);
    }

    /// Rebuild the tab model and the toolbar state from the engine + router.
    fn sync_tabs(&self, ui: &AppWindow) {
        let engine = self.engine.borrow();
        let router = self.router.borrow();
        let active = engine.active_id();
        let rows: Vec<TabData> = engine
            .tabs()
            .iter()
            .map(|t| TabData {
                id: t.id,
                title: display_title(&t.title, &t.url).into(),
                initial: tab_initial(&t.title, &t.url).into(),
                url: t.url.clone().into(),
                loading: t.loading,
                container: router.is_active(t.id),
                active: Some(t.id) == active,
            })
            .collect();
        let changed = self.tabs_model.row_count() != rows.len()
            || rows.iter().enumerate().any(|(i, r)| self.tabs_model.row_data(i).as_ref() != Some(r));
        if changed {
            self.tabs_model.set_vec(rows);
        }

        let Some(tab) = engine.active_tab() else {
            ui.set_page_is_web(false);
            return;
        };
        let url = tab.url.clone();
        // Never overwrite what the user is typing.
        if !ui.get_omnibox_focused() {
            let shown_url = if url.starts_with("about:") { String::new() } else { url.clone() };
            if ui.get_url_text().as_str() != shown_url {
                ui.set_url_text(shown_url.into());
            }
        }
        let web = is_web(&url);
        ui.set_page_secure(url.starts_with("https://"));
        ui.set_page_is_web(web);
        ui.set_page_loading(tab.loading);
        ui.set_can_go_back(engine.can_go_back());
        ui.set_can_go_forward(engine.can_go_forward());
        ui.set_container_active(router.is_active(tab.id));
        ui.set_container_available(self.flags.runtime_available.get());
        ui.set_zoom_percent((tab.zoom * 100.0).round() as i32);
        ui.set_bookmarked(web && self.db.is_bookmarked(&url).unwrap_or(false));
        let title = format!("{} — Prism", display_title(&tab.title, &tab.url));
        if ui.get_window_title().as_str() != title {
            ui.set_window_title(title.into());
        }
    }

    fn sync_downloads(&self) {
        let downloads = self.downloads.borrow();
        let rows: Vec<DownloadRow> = downloads
            .items()
            .iter()
            .map(|item| DownloadRow {
                id: item.record.id as i32,
                filename: item.record.filename.clone().into(),
                detail: item.detail().into(),
                source: item.source().into(),
                when: format_relative(item.record.started_at).into(),
                progress: item.progress(),
                state: match item.record.state {
                    DownloadState::InProgress => 0,
                    DownloadState::Completed => 1,
                    DownloadState::Failed => 2,
                    DownloadState::Canceled => 3,
                },
            })
            .collect();
        let changed = self.downloads_model.row_count() != rows.len()
            || rows.iter().enumerate().any(|(i, r)| self.downloads_model.row_data(i).as_ref() != Some(r));
        if changed {
            self.downloads_model.set_vec(rows);
        }
        if let Some(ui) = self.ui.upgrade() {
            for state in [ui.global::<DownloadsState>(), self.popover.global::<DownloadsState>()] {
                state.set_active_count(downloads.active_count() as i32);
                state.set_overall_progress(downloads.overall_progress());
            }
        }
    }

    fn refresh_bookmarks_bar(&self) {
        let rows: Vec<BookmarkRow> = self
            .db
            .bookmarks_in_folder(crate::storage::db::BOOKMARKS_BAR)
            .unwrap_or_default()
            .into_iter()
            .map(|b| BookmarkRow { id: b.id as i32, title: b.title.into(), url: b.url.into(), folder: b.folder.into() })
            .collect();
        self.bookmarks_bar.set_vec(rows);
    }

    // ---------------- Banner ----------------

    fn banner(&self, text: &str, error: bool, seconds: Option<u64>) {
        let Some(ui) = self.ui.upgrade() else { return };
        ui.set_banner_text(text.into());
        ui.set_banner_is_error(error);
        ui.set_banner_action(SharedString::new());
        *self.banner_action.borrow_mut() = None;
        self.banner_until.set(seconds.map(|s| Instant::now() + Duration::from_secs(s)));
    }

    fn banner_with_action(&self, text: &str, label: &str, action: BannerAction, seconds: Option<u64>) {
        self.banner(text, false, seconds);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_banner_action(label.into());
        }
        *self.banner_action.borrow_mut() = Some(action);
    }

    fn clear_banner(&self, ui: &AppWindow) {
        self.banner_until.set(None);
        *self.banner_action.borrow_mut() = None;
        ui.set_banner_text(SharedString::new());
        ui.set_banner_action(SharedString::new());
    }

    // ---------------- Session ----------------

    fn session_urls(&self) -> Vec<String> {
        self.engine.borrow().tabs().iter().map(|t| t.url.clone()).filter(|u| is_web(u)).collect()
    }

    fn save_session(&self) {
        let path = session_path();
        let urls = self.session_urls();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        let written = serde_json::to_vec(&urls)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&tmp, bytes))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(err) = written {
            eprintln!("prism: could not save the session: {err}");
        }
    }

    /// Called once the event loop has ended, still on the UI thread.
    pub fn shutdown(&self) {
        let _ = self.popover.hide();
        self.save_session();
        if self.config_save_at.get().is_some() {
            self.save_config_now();
        }
        self.downloads.borrow_mut().cancel_all(&self.db);
        self.router.borrow_mut().close_all();
        if self.config.borrow().privacy.clear_on_exit {
            self.clear_on_exit();
        }
    }

    /// "Clear on exit": history, the download list and all website data. The
    /// WebKit part is asynchronous, so GTK is pumped (up to 5 s) until it ends.
    fn clear_on_exit(&self) {
        let _ = self.db.clear_history(0);
        let _ = self.db.clear_downloads(0);
        let _ = std::fs::remove_file(session_path());
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        self.engine.borrow().clear_all_site_data(0, move |result| {
            if let Err(err) = result {
                eprintln!("prism: clearing website data failed: {err}");
            }
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
            gtk::main_iteration_do(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn resolve_dark(override_: Option<bool>, mode: ThemeMode, system: Option<bool>) -> bool {
    override_.unwrap_or(match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => system.unwrap_or(true),
    })
}

fn engine_options(config: &Config, disable_gpu: bool) -> EngineOptions {
    EngineOptions {
        hardware_acceleration: config.engine.hardware_acceleration && !disable_gpu,
        user_agent: config.engine.custom_user_agent.clone(),
        do_not_track: config.privacy.do_not_track,
        default_zoom: config.appearance.default_zoom,
        search_template: config.general.search_engine_url.clone(),
        data_dir: data_dir().join("webdata"),
    }
}

fn data_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from("/tmp")).join("prism")
}

fn session_path() -> PathBuf {
    data_dir().join("session.json")
}

fn load_session() -> Vec<String> {
    std::fs::read(session_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|u| is_web(u))
        .collect()
}

/// Tabs to open at startup, per the configured startup mode. A URL from the
/// command line replaces the New Tab/Homepage tab and is added after restored tabs.
fn startup_tabs(config: &Config, cli_url: Option<&str>) -> Vec<Option<String>> {
    let cli_url = cli_url.map(str::to_string);
    match config.general.startup_mode {
        StartupMode::Restore => {
            let mut tabs: Vec<Option<String>> = load_session().into_iter().map(Some).collect();
            if let Some(url) = cli_url {
                tabs.push(Some(url));
            }
            if tabs.is_empty() {
                tabs.push(None);
            }
            tabs
        }
        StartupMode::Custom if cli_url.is_none() => {
            let home = config.general.homepage_url.trim();
            vec![(!home.is_empty()).then(|| home.to_string())]
        }
        _ => vec![cli_url],
    }
}

fn is_web(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn display_title(title: &str, url: &str) -> String {
    if !title.trim().is_empty() {
        return title.trim().to_string();
    }
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string()))
        .unwrap_or_else(|| "New Tab".into())
}

fn tab_initial(title: &str, url: &str) -> String {
    display_title(title, url)
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "P".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_resolution_prefers_override_then_mode_then_system() {
        assert!(resolve_dark(Some(true), ThemeMode::Light, Some(false)));
        assert!(!resolve_dark(None, ThemeMode::Light, Some(true)));
        assert!(resolve_dark(None, ThemeMode::Dark, Some(false)));
        assert!(!resolve_dark(None, ThemeMode::System, Some(false)));
        assert!(resolve_dark(None, ThemeMode::System, None));
    }

    #[test]
    fn startup_tabs_follow_the_mode() {
        let mut config = Config::default();
        assert_eq!(startup_tabs(&config, None), vec![None]);
        assert_eq!(startup_tabs(&config, Some("example.com")), vec![Some("example.com".to_string())]);
        config.general.startup_mode = StartupMode::Custom;
        config.general.homepage_url = "https://home.example".into();
        assert_eq!(startup_tabs(&config, None), vec![Some("https://home.example".to_string())]);
        assert_eq!(startup_tabs(&config, Some("a.b")), vec![Some("a.b".to_string())]);
        config.general.homepage_url.clear();
        assert_eq!(startup_tabs(&config, None), vec![None]);
    }

    #[test]
    fn titles_fall_back_to_the_host() {
        assert_eq!(display_title("", "https://www.example.com/x"), "example.com");
        assert_eq!(display_title("  Hi ", "https://x.y"), "Hi");
        assert_eq!(display_title("", "about:blank"), "New Tab");
        assert_eq!(tab_initial("", "https://www.example.com"), "E");
    }
}
