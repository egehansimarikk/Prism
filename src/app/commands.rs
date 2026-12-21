//! Everything a button, menu row or shortcut can ask for, by name.

use cef::{ImplBrowser, ImplBrowserHost, ImplFrame};
use slint::ComponentHandle;

use super::strip::{Tab, TabId};
use super::{App, in_browser, menus, on_ui_thread};
use crate::cef_engine::cdp;
use crate::sites;
use crate::ui::Popover;

impl App {
    fn active_id(&self) -> TabId {
        self.strip.borrow().active
    }

    /// Commands that mean something else in an app window; true if handled here.
    fn app_command(&self, name: &str) -> bool {
        match name {
            "new-tab" | "reopen-tab" | "open-history" | "open-bookmarks" | "open-downloads" | "open-extensions" | "settings"
            | "manage-apps" | "manage-profiles" | "manage-passwords" | "clear-data" | "import" | "update" | "open-file" => {
                let name = name.to_string();
                on_ui_thread(move |_| {
                    in_browser(|browser| {
                        browser.command(&name);
                        browser.raise();
                    });
                });
            }
            "close-tab" => self.quit(),
            "split" | "toggle-vertical" | "toggle-bookmarks-bar" | "search-tabs" | "focus-omnibox" | "home" | "bookmark" => {}
            _ => return false,
        }
        true
    }

    pub(super) fn command(&self, name: &str) {
        // Rows of the main menu close it; everything else leaves popovers alone.
        if self.shell().get_popover() == Popover::Menu && name != "menu" {
            self.close_popover();
        }
        if self.is_app() && self.app_command(name) {
            return;
        }
        let with_browser = |f: fn(&cef::Browser)| {
            if let Some(view) = self.active_view() {
                view.with_host(move |browser, _| f(browser));
            }
        };
        match name {
            "page-focus" => self.page_focus_changed(),
            "new-tab" => self.new_tab(),
            "install-app" => self.install_app(),
            "manage-apps" => self.open_page("settings/#apps"),
            "open-in-browser" => self.open_in_browser(),
            "copy-fingerprint" => crate::system::clipboard::copy_text(&self.shell().get_site_fingerprint()),
            "copy-url" => crate::system::clipboard::copy_text(&self.active_url()),
            "close-tab" => self.close_tab(self.active_id()),
            "reopen-tab" => self.reopen_closed(),
            "next-tab" => self.select_neighbour(1),
            "previous-tab" => self.select_neighbour(-1),
            "mute-tab" => self.tab_command("mute", self.active_id()),
            "quit" => self.quit(),
            "window-close" => self.quit(),
            "window-minimize" => self.minimize(),
            "window-maximize" => {
                let window = self.ui.window();
                window.set_maximized(!window.is_maximized());
            }

            "back" => {
                if let Some(view) = self.active_view() {
                    view.go_back();
                }
            }
            "forward" => with_browser(|b| b.go_forward()),
            "reload" => match self.active_view() {
                Some(_) => with_browser(|b| b.reload()),
                None => self.show_panes(),
            },
            "reload-hard" => with_browser(|b| b.reload_ignore_cache()),
            "stop" => with_browser(|b| b.stop_load()),
            "home" => {
                let url = self.home_url();
                self.navigate(self.active_id(), &url);
            }

            "focus-omnibox" => {
                if self.shell().get_fullscreen() {
                    self.input.borrow_mut().fullscreen = false;
                    self.set_fullscreen(false);
                    self.sync_page();
                }
                self.ui.invoke_focus_omnibox();
            }
            "omnibox-left" => {
                if self.shell().get_popover() == Popover::Suggestions {
                    self.shell().set_popover(Popover::None);
                }
                self.sync_page();
            }
            "escape" => self.leave_omnibox(),
            "close-popover" => {
                self.close_popover();
                self.ui.invoke_focus_page();
            }

            "find" => self.open_find(),
            "find-next" => self.find(true, true),
            "find-previous" => self.find(false, true),
            "find-close" => self.close_find(),

            "zoom-in" => self.zoom(1),
            "zoom-out" => self.zoom(-1),
            "zoom-reset" => self.zoom(0),
            "fullscreen" => {
                let on = !self.input.borrow().fullscreen;
                self.input.borrow_mut().fullscreen = on;
                self.set_fullscreen(on);
                self.sync_page();
            }

            "bookmark" => self.toggle_bookmark(),
            "bookmarks-bar-menu" => self.open_bookmarks_bar_menu(),
            "open-history" => self.open_page("history"),
            "open-bookmarks" => self.open_page("bookmarks"),
            "open-downloads" => self.open_page("downloads"),
            "open-extensions" => self.open_page("extensions"),
            "settings" => self.open_page("settings"),
            "manage-profiles" => self.open_page("settings/#profiles"),
            "manage-passwords" => self.open_page("settings/#passwords"),
            "clear-data" => self.open_page("settings/#privacy"),
            "import" => self.open_page("settings/#import"),
            "update" => self.open_tab(crate::system::updater::RELEASES_PAGE, true),
            "open-file" => self.open_file(),

            "toggle-bookmarks-bar" => self.services.update_config(|c| c.general.show_bookmarks_bar = !c.general.show_bookmarks_bar),
            "toggle-vertical" => self.services.update_config(|c| c.appearance.vertical_tabs = !c.appearance.vertical_tabs),
            "search-tabs" => {
                if !self.shell().get_vertical() {
                    self.command("toggle-vertical");
                }
            }
            "save-vertical-width" => {
                let width = self.shell().get_vertical_width() as u32;
                self.services.update_config(|c| c.appearance.vertical_tabs_width = width);
            }
            "split" => {
                if self.strip.borrow().panes().len() > 1 {
                    self.unsplit();
                } else {
                    self.split_with(None);
                }
            }

            "menu" => {
                if self.toggle_popover(Popover::Menu) {
                    let rows = if self.is_app() { self.app_menu() } else { self.main_menu() };
                    self.shell().set_menu(super::model(rows));
                }
            }
            "site-info" => {
                if self.toggle_popover(Popover::Site) {
                    self.refresh_site_panel();
                }
            }
            "downloads" => {
                if self.toggle_popover(Popover::Downloads) {
                    self.refresh_downloads();
                }
            }
            "media" => drop(self.toggle_popover(Popover::Media)),
            "extensions-list" => drop(self.toggle_popover(Popover::Extensions)),
            "profiles" => {
                if self.toggle_popover(Popover::Profiles) {
                    let current = self.services.profile_id.as_str();
                    let rows = self.services.profiles.list().iter().map(|p| menus::profile_row(&self.services.profiles, p, p.id == current)).collect();
                    self.shell().set_profiles(super::model(rows));
                }
            }
            "new-profile" => {
                self.close_popover();
                self.ask_new_profile();
            }
            "logins" => self.show_logins(),
            "screenshot" => self.open_popover(Popover::Capture),
            "print" => self.open_popover(Popover::Print),

            "toggle-shield" => self.toggle_shield(),
            "show-popup" => {
                let blocked = {
                    let mut strip = self.strip.borrow_mut();
                    let id = strip.active;
                    strip.get_mut(id).and_then(|t| Some((t.view.as_ref()?.id, t.blocked_popup.take()?)))
                };
                self.close_popover();
                if let Some((view, url)) = blocked {
                    self.open_tab_from(view, &url, true);
                }
            }
            "clear-site" => self.ask_clear_site(),

            "group-new-tab" => self.new_tab_in_group(),
            "group-dissolve" => self.end_group(false),
            "group-close" => self.end_group(true),

            "login-save" => self.save_login(),
            "login-skip" => self.dismiss_login(false),
            "login-never" => self.dismiss_login(true),

            "toast-action" => {
                let action = self.toast_action.borrow_mut().take();
                self.close_toast();
                if let Some(action) = action {
                    action(self);
                }
            }
            "toast-close" => self.close_toast(),

            "shot-copy" => self.screenshot(false, false),
            "shot-save" => self.screenshot(false, true),
            "page-copy" => self.screenshot(true, false),
            "page-save" => self.screenshot(true, true),
            "save-page" => self.save_page(),
            "reader" => self.toggle_reader(),
            "view-source" => self.view_source(),
            "devtools" => {
                if let Some(view) = self.active_view() {
                    view.toggle_dev_tools();
                }
            }
            _ => {
                if let Some(number) = name.strip_prefix("tab-").and_then(|n| n.parse().ok()) {
                    self.select_number(number);
                }
            }
        }
    }

    /// `prism://<name>/` in a tab of its own; an open one is reused.
    pub(super) fn open_page(&self, name: &str) {
        self.close_popover();
        let url = if name.contains('/') { format!("prism://{name}") } else { format!("prism://{name}/") };
        let base = |u: &str| u.split('#').next().unwrap_or_default().to_string();
        let open = self.strip.borrow().tabs.iter().find(|t| base(&t.url) == base(&url)).map(|t| t.id);
        let on_start_page = self.strip.borrow().active_tab().filter(|t| t.url == super::NEW_TAB).map(|t| t.id);
        match open.or(on_start_page) {
            Some(id) => {
                self.select(id);
                if open.is_none() || url.contains('#') {
                    self.navigate(id, &url);
                }
                self.ui.invoke_focus_page();
            }
            None => self.open_tab(&url, true),
        }
    }

    fn open_file(&self) {
        self.services.runtime.spawn(async {
            if let Some(file) = rfd::AsyncFileDialog::new().set_title("Open file").pick_file().await
                && let Ok(url) = url::Url::from_file_path(file.path())
            {
                on_ui_thread(move |app| app.open_tab(url.as_str(), true));
            }
        });
    }

    pub(super) fn view_source(&self) {
        let url = self.strip.borrow().active_tab().map(|t| t.url.clone()).unwrap_or_default();
        if url.starts_with("http") || url.starts_with("file:") {
            let opener = Some(self.active_id());
            self.add_tab(Tab { opener, ..Tab::new(&format!("view-source:{url}")) }, true);
        }
    }

    pub(super) fn tab_command(&self, name: &str, id: i32) {
        match name {
            "select" => {
                self.select(id);
                self.ui.invoke_focus_page();
            }
            "close" => self.close_tab(id),
            "menu" => self.open_tab_menu(id),
            "mute" => {
                let muted = self.strip.borrow().get(id).is_some_and(|t| t.muted);
                self.set_muted(id, !muted);
            }
            "pin" => self.change(id, |t| t.pinned = !t.pinned),
            "toggle-group" => {
                if let Some(group) = self.strip.borrow_mut().group_mut(id) {
                    group.collapsed = !group.collapsed;
                }
                self.sync();
            }
            "edit-group" => self.edit_group(id),
            _ => {}
        }
    }

    pub(super) fn pane_command(&self, pane: i32, name: &str) {
        let id = self.strip.borrow().panes().get(pane.max(0) as usize).copied();
        let Some(id) = id else { return };
        if name == "unsplit" {
            // Keep the other half.
            let other = self.strip.borrow().panes().into_iter().find(|p| *p != id);
            self.unsplit();
            if let Some(other) = other {
                self.select(other);
            }
            return;
        }
        self.select(id);
        let loading = self.strip.borrow().get(id).is_some_and(|t| t.loading);
        self.command(if name == "reload" && loading { "stop" } else { name });
    }

    pub(super) fn pane_entered(&self, pane: i32, text: &str) {
        let id = self.strip.borrow().panes().get(pane.max(0) as usize).copied();
        let url = super::address::resolve(text, &self.services.config().general.search_engine_url);
        if let (Some(id), Some(url)) = (id, url) {
            self.select(id);
            self.navigate(id, &url);
            self.ui.invoke_focus_page();
        }
    }

    /// Rows in lists: `id` is what the row stands for.
    pub(super) fn item(&self, name: &str, id: &str) {
        let number = id.parse::<i64>().unwrap_or(0);
        let downloads = &self.services.downloads;
        match name {
            "open-background" => self.open_tab(id, false),
            "hid-forget" => self.hid_forget(id),
            "bookmark-menu" => self.open_bookmark_menu(number),
            "context" => self.run_context(id),
            "fill" => self.fill_login(number),
            "profile" => {
                self.close_popover();
                if let Err(err) = crate::profiles::launch(id) {
                    self.error(&format!("The profile could not be opened: {err:#}"));
                }
            }
            "group-color" => {
                if let Some(group) = self.strip.borrow_mut().group_mut(self.editing_group.get()) {
                    group.color = number as usize;
                }
                self.shell().set_group_color(number as i32);
                self.sync();
            }
            "script" => self.toggle_script(number),

            "extension" => self.extension_button(id),
            "extension-menu" => self.open_extension_menu(id),
            "extension-pin" => {
                let pinned = self.services.extensions.get(id).is_some_and(|e| e.record.pinned);
                if let Err(err) = self.services.extensions.set_pinned(id, !pinned) {
                    self.error(&format!("{err:#}"));
                }
                self.extensions_changed();
            }

            "download-pause" => downloads.pause(number),
            "download-resume" => downloads.resume(number),
            "download-cancel" => downloads.cancel(number),
            "download-open" | "download-folder" => {
                let Some(row) = downloads.find(number) else { return };
                if name == "download-open" {
                    crate::system::desktop::open_path(&row.path);
                } else {
                    self.services.runtime.spawn(async move { crate::system::desktop::show_in_folder(&row.path).await });
                }
            }
            "download-retry" => {
                if !downloads.retry(number)
                    && let Some(url) = downloads.url(number)
                {
                    self.download(&url);
                }
            }

            "media-show" => {
                self.close_popover();
                self.show_view(number as u32);
            }
            "media-toggle" => self.services.media.command(number as u32, "toggle", 0.0),
            "media-next" => self.services.media.command(number as u32, "next", 0.0),
            "media-previous" => self.services.media.command(number as u32, "previous", 0.0),
            _ => {}
        }
    }

    pub(super) fn media_seek(&self, view: i32, seconds: f32) {
        self.services.media.seek(view as u32, f64::from(seconds));
    }

    pub(super) fn show_view(&self, view: u32) {
        let id = self.strip.borrow_mut().by_view(view).map(|t| t.id);
        if let Some(id) = id {
            self.select(id);
        }
    }

    pub(super) fn download(&self, url: &str) {
        if let Some(view) = self.active_view().or_else(|| self.views().into_iter().next()) {
            let url = url.to_string();
            view.with_host(move |_, host| host.start_download(Some(&url.as_str().into())));
        }
    }

    // ---------------- Find in page ----------------

    fn open_find(&self) {
        self.shell().set_find_open(true);
        self.ui.invoke_focus_find();
        self.find(true, false);
    }

    /// `next`: go on from the current match; otherwise start a new search.
    pub(super) fn find(&self, forward: bool, next: bool) {
        let shell = self.shell();
        let text = shell.get_find_text();
        if !shell.get_find_open() {
            self.open_find();
            return;
        }
        if text.is_empty() {
            shell.set_find_total(0);
            shell.set_find_current(0);
        }
        if let Some(view) = self.active_view() {
            view.find(&text, forward, shell.get_find_case(), next);
        }
    }

    pub(super) fn close_find(&self) {
        if !self.shell().get_find_open() {
            return;
        }
        self.shell().set_find_open(false);
        if let Some(view) = self.active_view() {
            view.with_host(|_, host| host.stop_finding(0));
        }
        self.ui.invoke_focus_page();
    }

    // ---------------- Site panel ----------------

    /// The address the active tab is about (for a certificate warning, the refused site).
    fn active_url(&self) -> String {
        self.strip.borrow().active_tab().map(|t| super::address::shown(&t.url).into_owned()).unwrap_or_default()
    }

    pub(super) fn refresh_site_panel(&self) {
        let url = self.active_url();
        let url_of_panel = url.clone();
        let host = crate::services::host_of(&url);
        let (certificate, refused_page) = {
            let strip = self.strip.borrow();
            let tab = strip.active_tab();
            (tab.and_then(|t| t.certificate.clone()), tab.is_some_and(|t| t.url.starts_with("prism://certerror/")))
        };
        let shell = self.shell();
        let web = url.starts_with("http");
        // (level, status, sentence): level 0 is neutral, 1 secure, 2 not secure, 3 invalid certificate.
        let (level, status, security) = match (&certificate, web) {
            _ if url.starts_with("prism://") => (0, "Prism page", "This page is part of Prism."),
            _ if url.starts_with("chrome-extension://") => (0, "Extension page", "This page belongs to an extension."),
            (_, false) => (0, "Not a web page", "This page is not from the web."),
            (_, _) if refused_page => (3, "Invalid certificate", "Prism blocked this site because its certificate cannot be trusted."),
            (Some(c), _) if c.valid => (1, "Secure", "The connection is encrypted and the certificate of this site is trusted."),
            (Some(_), _) => (3, "Invalid certificate", "The certificate of this site is not valid. Others may be reading along."),
            (None, _) if url.starts_with("https://") => (1, "Secure", "The connection is encrypted."),
            (None, _) => (2, "Not secure", "The connection is not encrypted. Do not enter passwords here."),
        };
        shell.set_site_host(if host.is_empty() { url } else { host.clone() }.into());
        shell.set_site_security(security.into());
        shell.set_site_status(status.into());
        shell.set_site_level(level);
        shell.set_site_fingerprint(certificate.as_ref().map(|c| c.details.sha256.clone()).unwrap_or_default().into());
        shell.set_site_certificate(super::model(certificate.as_ref().map(certificate_rows).unwrap_or_default()));
        let rows = if web {
            sites::PERMISSIONS
                .iter()
                .map(|(key, label)| crate::ui::PermissionRow {
                    key: (*key).into(),
                    label: (*label).into(),
                    value: match self.services.sites.get(&host, key).as_deref() {
                        Some("allow") => 1,
                        Some("block") => 2,
                        _ => 0,
                    },
                })
                .collect()
        } else {
            Vec::new()
        };
        shell.set_permissions(super::model(rows));
        shell.set_site_scripts(super::model(self.scripts_here()));
        shell.set_site_devices(super::model(self.hid_grant_rows(&url_of_panel)));
    }

    pub(super) fn set_permission(&self, key: &str, value: i32) {
        let host = crate::services::host_of(&self.active_url());
        let value = match value {
            1 => Some("allow"),
            2 => Some("block"),
            _ => None,
        };
        self.services.sites.set(&host, key, value);
        self.refresh_site_panel();
        if [sites::COOKIES, sites::JAVASCRIPT].contains(&key) {
            self.toast_with("Reload the page to apply this.", "Reload", |app| app.command("reload"));
        }
    }

    fn toggle_shield(&self) {
        let url = self.active_url();
        if !self.services.config().privacy.adblock_enabled {
            self.services.update_config(|c| c.privacy.adblock_enabled = true);
        } else {
            let on = self.services.sites.shield_on(&url);
            self.services.sites.set(&crate::services::host_of(&url), sites::SHIELD, on.then_some("off"));
        }
        self.sync_page();
        self.command("reload");
    }

    fn ask_clear_site(&self) {
        let Some(view) = self.active_view() else { return };
        let Ok(parsed) = url::Url::parse(&self.active_url()) else { return };
        let origin = parsed.origin().ascii_serialization();
        self.close_popover();
        let prompt = super::prompts::Spec {
            title: format!("Delete the data of {}?", parsed.host_str().unwrap_or_default()),
            message: "Cookies and stored data go; you will be signed out there.".into(),
            accept: "Delete".into(),
            reject: "Cancel".into(),
            danger: true,
            ..Default::default()
        };
        self.prompt(None, prompt, move |_, answer| {
            if answer.is_none() {
                return;
            }
            let grants = crate::services::db().hid_grants(&origin).unwrap_or_default();
            for grant in grants {
                drop(crate::services::db().revoke_hid(&origin, grant.vendor_id, grant.product_id));
            }
            crate::hid::bridge::revoke(view.id);
            let reloaded = view.clone();
            let params = serde_json::json!({ "origin": origin, "storageTypes": "all" });
            cdp::call(&view, None, "Storage.clearDataForOrigin", params, move |result| {
                reloaded.with_host(|browser, _| browser.reload());
                on_ui_thread(move |app| match result {
                    Ok(_) => app.toast("The site's data was deleted."),
                    Err(err) => app.error(&format!("The site's data was not deleted: {err}")),
                });
            });
        });
    }

    // ---------------- Groups ----------------

    pub(super) fn edit_group(&self, id: i32) {
        let Some(group) = self.strip.borrow().group(id).cloned() else { return };
        self.editing_group.set(id);
        let shell = self.shell();
        shell.set_group_name(group.title.into());
        shell.set_group_color(group.color as i32);
        let colors = super::strip::GROUP_COLORS.iter().map(|(r, g, b)| slint::Color::from_rgb_u8(*r, *g, *b)).collect();
        shell.set_group_colors(super::model(colors));
        self.anchor_at_pointer();
        self.open_popover(Popover::Group);
    }

    pub(super) fn rename_group(&self, name: &str) {
        if let Some(group) = self.strip.borrow_mut().group_mut(self.editing_group.get()) {
            group.title = name.trim().to_string();
        }
        self.sync();
    }

    fn new_tab_in_group(&self) {
        self.close_popover();
        let group = Some(self.editing_group.get());
        let opener = self.strip.borrow().tabs.iter().rfind(|t| t.group == group).map(|t| t.id);
        self.add_tab(Tab { opener, group, ..Tab::new(super::NEW_TAB) }, true);
        self.ui.invoke_focus_omnibox();
    }

    fn end_group(&self, close: bool) {
        self.close_popover();
        let group = Some(self.editing_group.get());
        let ids: Vec<TabId> = self.strip.borrow().tabs.iter().filter(|t| t.group == group).map(|t| t.id).collect();
        for id in ids {
            if close {
                self.close_tab(id);
            } else {
                self.change(id, |t| t.group = None);
            }
        }
    }

    pub(super) fn run_frame(&self, f: fn(&cef::Frame)) {
        if let Some(view) = self.active_view() {
            view.with_frame(f);
        }
    }

    pub(super) fn paste(&self, plain: bool) {
        crate::system::clipboard::before_paste();
        if plain { self.run_frame(|f| f.paste_and_match_style()) } else { self.run_frame(|f| f.paste()) }
    }
}

/// `2026-12-15` from Unix time (days since the epoch → civil date).
/// What the certificate viewer lists, top to bottom.
fn certificate_rows(certificate: &super::strip::Certificate) -> Vec<crate::ui::DetailRow> {
    let d = &certificate.details;
    let names = match d.names.len() {
        0 | 1 => d.names.join(", "),
        n if n <= 6 => d.names.join("\n"),
        n => format!("{}\nand {} more", d.names[..6].join("\n"), n - 6),
    };
    // Long hex strings on lines of sixteen bytes, which fit the panel's width.
    let lines = |hex: &str| match hex.match_indices(':').nth(15) {
        Some((at, _)) => format!("{}\n{}", &hex[..at], &hex[at + 1..]),
        None => hex.to_string(),
    };
    let when = |seconds: i64| if seconds == 0 { String::new() } else { date(seconds) };
    [
        ("Problem", certificate.problem.clone()),
        ("Issued to", d.subject.clone()),
        ("Valid for", if d.names.len() > 1 || d.names.first().is_some_and(|n| *n != d.subject) { names } else { String::new() }),
        ("Issued by", d.issuer.clone()),
        ("Valid from", when(d.valid_from)),
        ("Valid until", when(d.valid_until)),
        ("Serial number", lines(&d.serial)),
        ("Signature", d.signature.clone()),
        ("Public key", d.key.clone()),
        ("SHA-256 fingerprint", lines(&d.sha256)),
    ]
    .into_iter()
    .filter(|(_, value)| !value.is_empty())
    .map(|(label, value)| crate::ui::DetailRow { label: label.into(), value: value.into() })
    .collect()
}

fn date(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::date;

    #[test]
    fn dates_are_civil() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(951_782_400), "2000-02-29");
        assert_eq!(date(1_797_292_800), "2026-12-15");
        assert_eq!(date(-1), "1969-12-31");
    }
}
