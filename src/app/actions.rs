//! Toolbar, omnibox, find, zoom, bookmark, site-info, download and keyboard
//! shortcut actions.

use std::rc::Rc;

use slint::{ComponentHandle, Model, SharedString};

use super::{App, BannerAction, is_web, post};
use crate::browser::engine::{https_upgrade, origin_of};
use crate::browser::hybrid_router::HandoffReason;
use crate::config::ZOOM_LEVELS;
use crate::storage::db::{Permission, SuggestionKind};
use crate::{AppWindow, LibraryState, SettingsState, Suggestion};

/// Matches from history/bookmarks shown under the omnibox (plus the search row).
const MAX_SUGGESTIONS: usize = 6;

impl App {
    // ---------------- Navigation ----------------

    pub(super) fn navigate(&self, input: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.hide_suggestions(&ui);
        ui.invoke_blur_omnibox();
        let result = self.engine.borrow_mut().navigate(input);
        match result {
            Ok(url) if !url.is_empty() => self.engine.borrow().focus_page(),
            Ok(_) => {}
            Err(err) => self.banner(&format!("{err:#}"), true, Some(8)),
        }
        self.sync_tabs(&ui);
    }

    /// Take keyboard focus away from the omnibox (a click in the page or on
    /// empty chrome): close autocomplete and show the page URL again.
    pub(super) fn clear_omnibox_focus(&self, ui: &AppWindow) {
        if !ui.get_omnibox_focused() {
            return;
        }
        self.hide_suggestions(ui);
        ui.invoke_blur_omnibox();
        self.sync_tabs(ui);
    }

    /// Open `url` in the active tab (bookmarks bar, Library, suggestions).
    pub(super) fn open_url(&self, url: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.close_pages(&ui);
        ui.set_show_menu(false);
        if self.engine.borrow().active_id().is_none() {
            self.pending_tabs.borrow_mut().push(Some(url.to_string()));
            return;
        }
        self.navigate(url);
    }

    pub(super) fn go_home(&self) {
        let home = self.config.borrow().general.homepage_url.trim().to_string();
        if home.is_empty() {
            self.refresh_newtab_sites();
            self.refresh_weather(false);
            self.engine.borrow_mut().show_start_page();
            if let Some(ui) = self.ui.upgrade() {
                self.sync_tabs(&ui);
            }
        } else {
            self.navigate(&home);
        }
    }

    pub(super) fn new_tab(&self) {
        self.pending_tabs.borrow_mut().push(None);
        // Like other browsers: a new tab starts with the cursor in the omnibox.
        if let Some(ui) = self.ui.upgrade() {
            self.close_popovers(&ui);
            self.close_pages(&ui);
            ui.set_url_text(SharedString::new());
            ui.invoke_focus_omnibox();
        }
    }

    pub(super) fn close_tab(&self, id: i32) {
        self.router.borrow_mut().close(id);
        self.gm_tab_closed(id);
        let remaining = {
            let mut engine = self.engine.borrow_mut();
            engine.close_tab(id);
            engine.tabs().len()
        };
        self.session_dirty.set(true);
        if remaining == 0 {
            // Closing the last tab closes the window, like other browsers.
            let _ = slint::quit_event_loop();
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            self.sync_tabs(&ui);
        }
    }

    pub(super) fn select_tab(&self, id: i32) {
        self.engine.borrow_mut().select(id);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_show_site_info(false);
            if ui.get_show_find() {
                // Re-run the search in the newly selected page.
                let query = ui.get_find_text();
                ui.set_find_current(0);
                ui.set_find_total(0);
                self.engine.borrow().find(&query, false);
            }
            self.sync_tabs(&ui);
        }
    }

    // ---------------- Hybrid container ----------------

    pub(super) fn hand_off(&self, ui: &AppWindow, tab: i32, url: &str, reason: HandoffReason) {
        let mut router = self.router.borrow_mut();
        if router.is_active(tab) {
            return;
        }
        let detected = matches!(reason, HandoffReason::Drm(_) | HandoffReason::WebHid);
        if detected && !router.auto_handoff() {
            drop(router);
            self.banner_with_action(
                &reason.describe(),
                "Open in container",
                BannerAction::OpenInContainer { tab, url: url.to_string() },
                Some(20),
            );
            return;
        }
        match router.launch(tab, url) {
            Ok(()) => {
                drop(router);
                self.banner(&reason.describe(), false, Some(8));
            }
            Err(err) => {
                drop(router);
                self.banner(&format!("{err:#}"), true, Some(12));
            }
        }
        self.sync_tabs(ui);
    }

    pub(super) fn toggle_container(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let (id, url) = {
            let engine = self.engine.borrow();
            let Some(tab) = engine.active_tab() else { return };
            (tab.id, engine.live_url(tab.id).unwrap_or_else(|| tab.url.clone()))
        };
        if self.router.borrow().is_active(id) {
            self.router.borrow_mut().close(id);
            self.banner("Compatibility container closed.", false, Some(4));
            self.sync_tabs(&ui);
            return;
        }
        if !self.flags.runtime_available.get() {
            self.banner_with_action(
                "No Chromium-based browser is installed for the Hybrid Container.",
                "Set up",
                BannerAction::OpenSystemSettings,
                Some(12),
            );
            return;
        }
        if !is_web(&url) {
            self.banner("Open a website first, then move it to the container.", false, Some(6));
            return;
        }
        self.hand_off(&ui, id, &url, HandoffReason::Manual);
    }

    /// HTTPS-only refused a plain-HTTP load. The navigation hook cannot tell
    /// frames from the main document, so only a load that starts while the tab
    /// is idle (a link click or typed URL) is upgraded automatically; anything
    /// else (redirects, subframes) is offered through the banner.
    pub(super) fn insecure_blocked(&self, tab: i32, url: &str) {
        let Some(upgraded) = https_upgrade(url) else { return };
        let idle = self.engine.borrow().tab(tab).is_some_and(|t| !t.loading || t.url == url);
        if idle {
            if let Err(err) = self.engine.borrow_mut().load_in_tab(tab, &upgraded) {
                self.banner(&format!("{err:#}"), true, Some(8));
            }
            return;
        }
        let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
        self.banner_with_action(
            &format!("HTTPS-Only Mode blocked an insecure connection to {host}."),
            "Try HTTPS",
            BannerAction::TryHttps { tab, url: upgraded },
            Some(15),
        );
    }

    pub(super) fn banner_action_clicked(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let action = self.banner_action.borrow_mut().take();
        self.clear_banner(&ui);
        match action {
            Some(BannerAction::OpenInContainer { tab, url }) => {
                self.hand_off(&ui, tab, &url, HandoffReason::Manual);
            }
            Some(BannerAction::AllowNotifications { origin }) => {
                let _ = self.db.set_permission(&origin, Permission::Notifications, true);
                self.banner("Notifications allowed. Reload the page to let it ask again.", false, Some(6));
            }
            Some(BannerAction::TryHttps { tab, url }) => {
                if let Err(err) = self.engine.borrow_mut().load_in_tab(tab, &url) {
                    self.banner(&format!("{err:#}"), true, Some(8));
                }
            }
            Some(BannerAction::ShowDownloads) => self.toggle_popover(&ui, Popover::Downloads),
            Some(BannerAction::OpenSystemSettings) => self.open_settings(&ui, 5),
            Some(BannerAction::ApproveConnect { ext_id, host }) => self.approve_connect(ext_id, &host),
            Some(BannerAction::ReloadTab { tab }) => self.engine.borrow().reload_tab(tab),
            Some(BannerAction::RestartContainer) => self.container_restart(),
            None => {}
        }
    }

    // ---------------- Omnibox autocomplete ----------------

    pub(super) fn omnibox_edited(&self, text: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let query = text.trim();
        if query.is_empty() {
            self.hide_suggestions(&ui);
            return;
        }
        ui.set_show_menu(false);
        ui.set_show_downloads(false);
        ui.set_show_site_info(false);
        let engine_name = self.config.borrow().general.search_engine_name.clone();
        let looks_like_url = self.engine.borrow().normalize(query) != self.config.borrow().search_url(query);
        let mut rows = vec![Suggestion {
            kind: 0,
            title: if looks_like_url {
                query.to_string().into()
            } else {
                format!("{query} — {engine_name} Search").into()
            },
            url: SharedString::new(),
        }];
        let matches = self.db.search_omnibox(query, MAX_SUGGESTIONS).unwrap_or_default();
        rows.extend(matches.into_iter().map(|s| Suggestion {
            kind: match s.kind {
                SuggestionKind::History => 1,
                SuggestionKind::Bookmark => 2,
            },
            title: if s.title.is_empty() { s.url.clone().into() } else { s.title.into() },
            url: s.url.into(),
        }));
        self.suggestions.set_vec(rows);
        ui.set_selected_suggestion(-1);
        ui.set_show_suggestions(true);
    }

    pub(super) fn suggestion_chosen(&self, index: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(row) = usize::try_from(index).ok().and_then(|i| self.suggestions.row_data(i)) else { return };
        if row.kind == 0 {
            let typed = ui.get_url_text();
            self.navigate(&typed);
        } else {
            ui.set_url_text(row.url.clone());
            self.navigate(&row.url);
        }
    }

    pub(super) fn hide_suggestions(&self, ui: &AppWindow) {
        ui.set_show_suggestions(false);
        ui.set_selected_suggestion(-1);
        self.suggestions.set_vec(Vec::new());
    }

    // ---------------- Find in page ----------------

    pub(super) fn open_find(&self, ui: &AppWindow) {
        if ui.get_show_find() {
            // Already open: the FindBar grabbed focus when created; re-run the search.
            let query = ui.get_find_text();
            self.engine.borrow().find(&query, false);
        }
        ui.set_show_find(true);
    }

    pub(super) fn close_find(&self, ui: &AppWindow) {
        self.engine.borrow().find_clear();
        ui.set_show_find(false);
        ui.set_find_current(0);
        ui.set_find_total(0);
        self.engine.borrow().focus_page();
    }

    pub(super) fn find(&self, query: &str, backwards: bool) {
        if query.is_empty() {
            self.engine.borrow().find_clear();
            if let Some(ui) = self.ui.upgrade() {
                ui.set_find_current(0);
                ui.set_find_total(0);
            }
            return;
        }
        self.engine.borrow().find(query, backwards);
    }

    // ---------------- Zoom ----------------

    pub(super) fn zoom_step(&self, direction: i32) {
        let current = self.engine.borrow().active_tab().map(|t| t.zoom).unwrap_or(1.0);
        let target = match direction {
            0 => 1.0,
            d if d > 0 => ZOOM_LEVELS.iter().copied().find(|z| *z > current + 1e-3).unwrap_or(ZOOM_LEVELS[ZOOM_LEVELS.len() - 1]),
            _ => ZOOM_LEVELS.iter().rev().copied().find(|z| *z < current - 1e-3).unwrap_or(ZOOM_LEVELS[0]),
        };
        self.engine.borrow_mut().set_zoom(target);
        if let Some(ui) = self.ui.upgrade() {
            self.sync_tabs(&ui);
        }
    }

    // ---------------- Bookmarks ----------------

    pub(super) fn toggle_bookmark(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let (title, url) = {
            let engine = self.engine.borrow();
            let Some(tab) = engine.active_tab() else { return };
            (tab.title.clone(), tab.url.clone())
        };
        if !is_web(&url) {
            return;
        }
        match self.db.toggle_bookmark(title.trim(), &url) {
            Ok(added) => {
                ui.set_bookmarked(added);
                self.refresh_bookmarks_bar();
                if ui.get_show_library() {
                    self.refresh_library();
                }
            }
            Err(err) => self.banner(&format!("Could not save the bookmark: {err:#}"), true, Some(8)),
        }
    }

    // ---------------- Site info ----------------

    pub(super) fn toggle_site_info(&self, ui: &AppWindow) {
        if ui.get_show_site_info() {
            ui.set_show_site_info(false);
            return;
        }
        let url = self.engine.borrow().active_tab().map(|t| t.url.clone()).unwrap_or_default();
        self.close_popovers(ui);
        let parsed = url::Url::parse(&url).ok();
        let host = parsed.as_ref().and_then(|u| u.host_str().map(str::to_string));
        let in_container = self.engine.borrow().active_id().is_some_and(|id| self.router.borrow().is_active(id));
        let (host_label, security) = match (parsed.as_ref().map(|u| u.scheme()), host) {
            (Some("https"), Some(h)) => (h, "Connection is secure. Information you send to this site is encrypted (TLS)."),
            (Some("http"), Some(h)) => (h, "Connection is not secure. Do not enter passwords or payment details on this site."),
            _ => ("Prism page".to_string(), "This is a built-in page. Site settings do not apply."),
        };
        let popover = &self.popover;
        popover.set_site_host(host_label.into());
        popover.set_site_security(
            if in_container {
                format!("{security} This site is open in the Hybrid Container.")
            } else {
                security.to_string()
            }
            .into(),
        );
        let origin = if is_web(&url) { origin_of(&url) } else { String::new() };
        let perms = self.db.permissions(&origin).unwrap_or_default();
        popover.set_site_notifications(perms.notifications);
        popover.set_site_autoplay(perms.autoplay);
        popover.set_site_mixed(perms.allow_mixed_content);
        popover.set_site_status(SharedString::new());
        popover.set_site_blocking_available(is_web(&url) && self.flags.adblock.get());
        popover.set_site_blocking(!self.flags.filters_paused_for(&url));
        let tab = self.engine.borrow().active_id().unwrap_or(0);
        popover.set_site_scripts(slint::ModelRc::new(slint::VecModel::from(self.site_scripts(tab, &url))));
        *self.site_origin.borrow_mut() = origin;
        ui.set_show_site_info(true);
    }

    /// Site Info's "Ad & tracker blocking" switch: pause or resume it for the
    /// site, then reload so the page loads with (or without) its blocked parts.
    pub(super) fn site_blocking_changed(&self, on: bool) {
        let origin = self.site_origin.borrow().clone();
        let Some(host) = url::Url::parse(&origin).ok().and_then(|u| u.host_str().map(str::to_string)) else { return };
        self.set_site_blocking(&host, on);
        self.popover.set_site_blocking(on);
        self.popover.set_site_status(if on { "Blocking resumed. Reloading…" } else { "Blocking paused on this site. Reloading…" }.into());
        if let Some(tab) = self.engine.borrow().active_id() {
            self.engine.borrow().reload_tab(tab);
        }
    }

    /// Site Info: run a userscript's menu command on the active page.
    pub(super) fn site_run_command(&self, ext_id: i32, command: &str) {
        let Some(tab) = self.engine.borrow().active_id() else { return };
        self.run_menu_command(tab, ext_id as i64, command);
        if let Some(ui) = self.ui.upgrade() {
            self.close_popovers(&ui);
        }
    }

    pub(super) fn site_permission_changed(&self, key: &str, value: bool) {
        let popover = &self.popover;
        let origin = self.site_origin.borrow().clone();
        if origin.is_empty() {
            return;
        }
        let (permission, note) = match key {
            "notifications" => (Permission::Notifications, "Applies the next time the site asks."),
            "autoplay" => (Permission::Autoplay, "Applied to this tab."),
            _ => (
                Permission::AllowMixedContent,
                "Saved. WebKitGTK always blocks active insecure content, so this only affects passive content after a reload.",
            ),
        };
        if let Err(err) = self.db.set_permission(&origin, permission, value) {
            popover.set_site_status(format!("Could not save: {err:#}").into());
            return;
        }
        if permission == Permission::Autoplay {
            let engine = self.engine.borrow();
            if let Some(id) = engine.active_id() {
                engine.set_autoplay(id, value);
            }
        }
        popover.set_site_status(note.into());
    }

    pub(super) fn clear_site_data(&self) {
        let popover = &self.popover;
        let Some(host) = url::Url::parse(&self.site_origin.borrow()).ok().and_then(|u| u.host_str().map(str::to_string)) else {
            return;
        };
        popover.set_site_status("Clearing…".into());
        // Site settings are site data too: back to defaults.
        let origin = self.site_origin.borrow().clone();
        if self.db.clear_permissions(&origin).is_ok() {
            let defaults = crate::storage::db::SitePermissions::default();
            popover.set_site_notifications(defaults.notifications);
            popover.set_site_autoplay(defaults.autoplay);
            popover.set_site_mixed(defaults.allow_mixed_content);
            if let Some(id) = self.engine.borrow().active_id() {
                self.engine.borrow().set_autoplay(id, defaults.autoplay);
            }
        }
        let label = host.clone();
        self.engine.borrow().clear_site_data(&host, move |result| {
            post(move |app, _| {
                app.popover.set_site_status(
                    match result {
                        Ok(0) => format!("{label} had no stored data."),
                        Ok(_) => format!("Cookies and site data for {label} were cleared. Reload to sign in again."),
                        Err(err) => format!("Could not clear site data: {err}"),
                    }
                    .into(),
                );
            });
        });
    }

    // ---------------- Overlays ----------------

    pub(super) fn close_popovers(&self, ui: &AppWindow) {
        ui.set_show_menu(false);
        ui.set_show_downloads(false);
        ui.set_show_site_info(false);
        self.hide_suggestions(ui);
    }

    /// Close the full-page views (Settings, Library, Extensions).
    pub(super) fn close_pages(&self, ui: &AppWindow) {
        ui.set_show_settings(false);
        ui.set_show_library(false);
        if ui.get_show_extensions() {
            self.close_extensions(ui);
        }
    }

    pub(super) fn toggle_popover(&self, ui: &AppWindow, which: Popover) {
        let open = match which {
            Popover::Menu => ui.get_show_menu(),
            Popover::Downloads => ui.get_show_downloads(),
        };
        self.close_popovers(ui);
        self.close_pages(ui);
        match which {
            Popover::Menu => ui.set_show_menu(!open),
            Popover::Downloads => {
                if !open {
                    self.sync_downloads();
                }
                ui.set_show_downloads(!open);
            }
        }
    }

    pub(super) fn open_library(&self, ui: &AppWindow, section: i32) {
        self.close_popovers(ui);
        self.close_pages(ui);
        let state = ui.global::<LibraryState>();
        state.set_section(section);
        state.set_query(SharedString::new());
        state.set_editing_id(-1);
        self.refresh_library();
        if section == 2 {
            self.sync_downloads();
        }
        ui.set_show_library(true);
    }

    pub(super) fn open_settings(&self, ui: &AppWindow, category: i32) {
        self.close_popovers(ui);
        self.close_pages(ui);
        let state = ui.global::<SettingsState>();
        state.set_category(category);
        state.set_query(SharedString::new());
        self.refresh_settings_status(ui);
        ui.set_show_settings(true);
    }

    /// Esc, handled centrally: autocomplete → popovers → full pages (innermost dialog first) → find → omnibox.
    pub(super) fn escape(&self, ui: &AppWindow) {
        if ui.get_show_suggestions() {
            self.hide_suggestions(ui);
            self.sync_tabs(ui);
            return;
        }
        if ui.get_show_menu() || ui.get_show_downloads() || ui.get_show_site_info() {
            self.close_popovers(ui);
            return;
        }
        if ui.get_show_settings() {
            let state = ui.global::<SettingsState>();
            if state.get_show_clear_dialog() {
                if !state.get_clearing() {
                    state.set_show_clear_dialog(false);
                }
            } else {
                ui.set_show_settings(false);
            }
            return;
        }
        if ui.get_show_extensions() {
            self.extensions_escape(ui);
            return;
        }
        if ui.get_show_library() {
            let state = ui.global::<LibraryState>();
            if state.get_editing_id() >= 0 {
                state.set_editing_id(-1);
            } else {
                ui.set_show_library(false);
            }
            return;
        }
        if ui.get_show_find() {
            self.close_find(ui);
            return;
        }
        if ui.get_omnibox_focused() {
            ui.invoke_blur_omnibox();
            self.sync_tabs(ui);
            self.engine.borrow().focus_page();
        }
    }

    // ---------------- Keyboard shortcuts ----------------

    pub(super) fn shortcut(&self, ui: &AppWindow, action: &str) {
        match action {
            "new-tab" => self.new_tab(),
            "close-tab" => {
                if let Some(id) = self.engine.borrow().active_id() {
                    // Deferred: closing may quit the event loop.
                    let _ = slint::invoke_from_event_loop(move || super::with_app(|app| app.close_tab(id)));
                }
            }
            "focus-omnibox" => {
                self.close_popovers(ui);
                self.close_pages(ui);
                ui.invoke_focus_omnibox();
            }
            "reload" => self.engine.borrow().reload(),
            "back" => self.engine.borrow().go_back(),
            "forward" => self.engine.borrow().go_forward(),
            "find" => {
                self.close_popovers(ui);
                self.close_pages(ui);
                self.open_find(ui);
            }
            "find-close" => self.close_find(ui),
            "history" => {
                if ui.get_show_library() && ui.global::<LibraryState>().get_section() == 0 {
                    ui.set_show_library(false);
                } else {
                    self.open_library(ui, 0);
                }
            }
            "bookmarks" => {
                if ui.get_show_library() && ui.global::<LibraryState>().get_section() == 1 {
                    ui.set_show_library(false);
                } else {
                    self.open_library(ui, 1);
                }
            }
            // Ctrl+J and the menu entry: the full-page Downloads view.
            "downloads" => {
                if ui.get_show_library() && ui.global::<LibraryState>().get_section() == 2 {
                    ui.set_show_library(false);
                } else {
                    self.open_library(ui, 2);
                }
            }
            // The toolbar button: the floating Downloads popover.
            "downloads-popover" => self.toggle_popover(ui, Popover::Downloads),
            "menu" => self.toggle_popover(ui, Popover::Menu),
            // A click on the chrome outside the open popover.
            "close-popovers" => self.close_popovers(ui),
            // A press on empty chrome (tab strip, toolbar gaps, …).
            "blur-omnibox" => self.clear_omnibox_focus(ui),
            "site-info" => self.toggle_site_info(ui),
            "settings" => {
                if ui.get_show_settings() {
                    ui.set_show_settings(false);
                } else {
                    self.open_settings(ui, 0);
                }
            }
            "settings-system" => self.open_settings(ui, 5),
            "extensions" => {
                if ui.get_show_extensions() {
                    self.close_extensions(ui);
                } else {
                    self.open_extensions(ui);
                }
            }
            "zoom-in" => self.zoom_step(1),
            "zoom-out" => self.zoom_step(-1),
            "zoom-reset" => self.zoom_step(0),
            "print" => {
                self.close_popovers(ui);
                self.engine.borrow().print();
            }
            "bookmark-page" => self.toggle_bookmark(),
            "container" => {
                self.close_popovers(ui);
                self.toggle_container();
            }
            "escape" => self.escape(ui),
            other => {
                if cfg!(debug_assertions) {
                    eprintln!("prism: unknown shortcut action {other:?}");
                }
            }
        }
        // Menu entries act once.
        if action != "menu" && ui.get_show_menu() {
            ui.set_show_menu(false);
        }
    }

    // ---------------- Downloads ----------------

    /// "Ask where to save": WebKit's download was refused; show the portal
    /// save dialog, then restart the download into the chosen path.
    pub(super) fn ask_where_to_save(&self, url: String, filename: String) {
        let dir = self.config.borrow().downloads.download_dir.clone();
        self.rt.spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Save download as")
                .set_directory(&dir)
                .set_file_name(&filename)
                .save_file()
                .await
                .map(|handle| handle.path().to_path_buf());
            post(move |app, _| {
                let Some(path) = picked else { return };
                app.downloads.borrow().policy.borrow_mut().approved.insert(url.clone(), path);
                if !app.engine.borrow().download(&url) {
                    app.downloads.borrow().policy.borrow_mut().approved.remove(&url);
                    app.banner("Could not restart the download.", true, Some(8));
                }
            });
        });
    }

    pub(super) fn download_open(&self, id: i32) {
        self.downloads.borrow().open(id as i64);
    }

    pub(super) fn download_show_in_folder(&self, id: i32) {
        self.downloads.borrow().show_in_folder(id as i64);
    }

    pub(super) fn download_cancel(&self, id: i32) {
        self.downloads.borrow_mut().cancel(&self.db, id as i64);
        self.sync_downloads();
    }

    pub(super) fn download_remove(&self, id: i32) {
        self.downloads.borrow_mut().remove(&self.db, id as i64);
        self.sync_downloads();
    }

    pub(super) fn downloads_clear_list(&self) {
        self.downloads.borrow_mut().clear_list(&self.db);
        self.sync_downloads();
    }

    pub(super) fn downloads_open_folder(&self) {
        let dir = self.config.borrow().downloads.download_dir.clone();
        let _ = std::fs::create_dir_all(&dir);
        crate::system::desktop::open_path(&dir);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Popover {
    Menu,
    Downloads,
}
