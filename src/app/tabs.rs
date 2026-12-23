//! Opening, closing, showing, splitting and sleeping tabs.

use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model};

use super::strip::{self, SavedTab, Tab, TabId};
use super::{App, Closed, NEW_TAB, address, in_browser, later, on_view};
use crate::cef_engine::view::{Geometry, ViewKind};
use crate::cef_engine::{View, ViewId};
use crate::config::Tabs;
use crate::services;
use crate::ui::{Frame, Popover, TabDrag};

const CLOSED_LIMIT: usize = 30;
/// A page that does not answer "may I close you?" is closed anyway.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);
/// True if a form on the page holds something the user typed.
const HAS_INPUT: &str = "Array.from(document.querySelectorAll('input,textarea')).some(e => \
    (/^(text|search|email|url|tel|number|password|)$/.test(e.type) || e.tagName === 'TEXTAREA') && e.value !== e.defaultValue) \
    || !!document.querySelector('[contenteditable=true]:focus')";

fn idle_for_sleep(tab: &Tab, settings: &Tabs) -> bool {
    settings.tab_sleep_enabled && !tab.pinned && !tab.loading && !tab.closing
        && tab.last_used.elapsed() > Duration::from_secs(u64::from(settings.tab_sleep_timeout_minutes) * 60)
}

impl App {
    fn geometry(&self, surface: usize) -> Geometry {
        let (width, height) = self.sizes.get()[surface.min(2)];
        Geometry { width: width.round() as i32, height: height.round() as i32, scale: self.ui.window().scale_factor() }
    }

    fn surface_of(&self, view: ViewId) -> Option<usize> {
        if self.popup.borrow().as_ref().is_some_and(|p| p.id == view) {
            return Some(2);
        }
        let strip = self.strip.borrow();
        strip.panes().iter().position(|id| strip.get(*id).is_some_and(|t| t.view.as_ref().is_some_and(|v| v.id == view)))
    }

    pub(super) fn view_at(&self, surface: usize) -> Option<View> {
        if surface == 2 {
            return self.popup.borrow().clone();
        }
        let strip = self.strip.borrow();
        strip.panes().get(surface).and_then(|id| strip.get(*id)).and_then(|t| t.view.clone())
    }

    /// The window (or the divider) changed a surface's size.
    pub(super) fn resized(&self, surface: usize, width: f32, height: f32) {
        if width < 1.0 || height < 1.0 || surface > 2 {
            return;
        }
        let mut sizes = self.sizes.get();
        sizes[surface] = (width, height);
        self.sizes.set(sizes);
        if surface < 2
            && let Some(view) = self.view_at(surface)
        {
            view.set_geometry(self.geometry(surface));
        }
    }

    pub(super) fn scale_changed(&self) {
        for surface in 0..3 {
            if let Some(view) = self.view_at(surface) {
                view.set_geometry(self.geometry(surface));
            }
        }
    }

    /// Put the newest frame of `view` on the screen.
    pub(super) fn draw(&self, view: &View, surface: usize) {
        let scale = self.ui.window().scale_factor();
        let mut out = Frame::default();
        if let Some(frame) = view.surface.frame() {
            out.page = frame.image();
            let size = out.page.size();
            (out.width, out.height) = (size.width as f32 / scale, size.height as f32 / scale);
        }
        let rect = crate::cef_engine::view::lock(&view.popup_rect).clone();
        if let (Some(rect), Some(frame)) = (rect, view.popup.frame()) {
            out.has_popup = true;
            out.popup = frame.image();
            (out.popup_x, out.popup_y) = (rect.x as f32, rect.y as f32);
            (out.popup_width, out.popup_height) = (rect.width as f32, rect.height as f32);
        }
        self.frames.set_row_data(surface, out);
    }

    pub(super) fn frame(&self, id: ViewId) {
        let Some(surface) = self.surface_of(id) else { return };
        if let Some(view) = self.view_at(surface) {
            self.draw(&view, surface);
        }
    }

    /// Make the panes show their tabs, waking them if needed, and hide the rest.
    pub(super) fn show_panes(&self) {
        if !self.ready.get() || self.quitting.get() {
            return;
        }
        let panes = self.strip.borrow().panes();
        let mut visible = Vec::new();
        for (surface, id) in panes.iter().enumerate() {
            let geometry = self.geometry(surface);
            let existing = self.strip.borrow().get(*id).and_then(|t| t.view.clone());
            let view = match existing {
                Some(view) => {
                    view.set_geometry(geometry);
                    view
                }
                None => {
                    let Some(url) = self.strip.borrow().get(*id).map(|t| t.url.clone()) else { continue };
                    let view = View::open(ViewKind::Tab, &url, geometry, self.id);
                    if let Some(tab) = self.strip.borrow_mut().get_mut(*id) {
                        tab.view = Some(view.clone());
                        tab.loading = true;
                        tab.crashed = false;
                    }
                    view
                }
            };
            if let Some(tab) = self.strip.borrow_mut().get_mut(*id) {
                tab.last_used = Instant::now();
            }
            if !self.shown.borrow().contains(&view.id) {
                view.set_visible(true);
            }
            self.draw(&view, surface);
            visible.push(view.id);
        }
        for surface in panes.len()..2 {
            self.frames.set_row_data(surface, Frame::default());
        }
        let hidden: Vec<ViewId> = self.shown.borrow().iter().filter(|v| !visible.contains(v)).copied().collect();
        for view in self.views().iter().filter(|v| hidden.contains(&v.id)) {
            view.set_focus(false);
            view.set_visible(false);
        }
        *self.shown.borrow_mut() = visible;
        self.check_picker();
        self.give_focus();
    }

    /// Tell Chromium which page has the keyboard.
    pub(super) fn give_focus(&self) {
        let focused = self.ui.get_page_focused() && self.input.borrow().window_focused;
        let target = self.keyboard_view().map(|v| v.id);
        let popup = self.popup.borrow().clone();
        for view in self.views().iter().chain(popup.iter()) {
            if Some(view.id) == target {
                view.set_focus(focused);
            } else if self.shown.borrow().contains(&view.id) {
                view.set_focus(false);
            }
        }
    }

    // ---------------- Opening ----------------

    /// Open what was typed, dropped or passed on the command line.
    pub(super) fn open_typed(&self, input: &str) {
        let config = self.services.config();
        if let Some(url) = address::resolve(input, &config.general.search_engine_url) {
            self.open_tab(&url, true);
        }
    }

    pub fn open_tab(&self, url: &str, active: bool) {
        self.add_tab(Tab::new(url), active);
    }

    pub fn open_tab_from(&self, opener: ViewId, url: &str, foreground: bool) {
        let opener = self.strip.borrow_mut().by_view(opener).map(|t| t.id);
        self.add_tab(Tab { opener, ..Tab::new(url) }, foreground);
    }

    pub(super) fn add_tab(&self, tab: Tab, active: bool) -> TabId {
        self.add_tab_at(tab, active, None)
    }

    /// `at` puts the tab there instead of next to its opener or at the end.
    fn add_tab_at(&self, mut tab: Tab, active: bool, at: Option<usize>) -> TabId {
        // An app window has one page; everything else opens in the browser.
        if self.is_app() && !self.strip.borrow().tabs.is_empty() {
            tab.opener = None;
            let id = in_browser(|browser| {
                if let Some(view) = &tab.view {
                    view.move_to(browser.id);
                }
                let id = browser.add_tab(tab, active);
                if active {
                    browser.raise();
                }
                id
            });
            return id.unwrap_or_default();
        }
        if tab.icon.is_none() {
            tab.icon = self.icon_of(&tab.url);
        }
        let sleeping = tab.view.is_none();
        let id = self.strip.borrow_mut().insert(tab);
        if let Some(at) = at {
            self.strip.borrow_mut().move_to(id, at);
        }
        self.animate_open(id);
        if active || self.strip.borrow().active_tab().is_none() {
            self.select(id);
        } else {
            if sleeping && self.ready.get() {
                self.load_in_background(id);
            }
            self.sync();
        }
        id
    }

    /// Let the row of a tab that is about to appear grow into place.
    fn animate_open(&self, id: TabId) {
        // Nothing to watch before the window is up.
        if !self.ready.get() {
            return;
        }
        self.entering.borrow_mut().insert(id);
        let time = Duration::from_millis(self.shell().get_tab_open_time() as u64);
        later(time, move |app| {
            app.entering.borrow_mut().remove(&id);
            app.sync_tabs();
        });
    }

    /// Keep the row of a closed tab on screen while it shrinks away.
    fn animate_close(&self, id: TabId) {
        self.entering.borrow_mut().remove(&id);
        self.leaving.borrow_mut().insert(id);
        let time = Duration::from_millis(self.shell().get_tab_close_time() as u64);
        later(time, move |app| {
            app.leaving.borrow_mut().remove(&id);
            app.sync_tabs();
        });
    }

    fn load_in_background(&self, id: TabId) {
        let Some(url) = self.strip.borrow().get(id).map(|t| t.url.clone()) else { return };
        let view = View::open(ViewKind::Tab, &url, self.geometry(0), self.id);
        view.set_visible(false);
        if let Some(tab) = self.strip.borrow_mut().get_mut(id) {
            tab.view = Some(view);
            tab.loading = true;
        }
    }

    pub(super) fn new_tab(&self) {
        self.open_tab(NEW_TAB, true);
        // Once the bar shows the new tab.
        later(Duration::ZERO, |app| app.ui.invoke_focus_omnibox());
    }

    pub(super) fn select(&self, id: TabId) {
        let changed = {
            let mut strip = self.strip.borrow_mut();
            if strip.index(id).is_none() {
                return;
            }
            std::mem::replace(&mut strip.active, id) != id
        };
        if changed {
            self.close_find();
            if self.shell().get_popover() != Popover::None {
                self.close_popover();
            }
            if self.ui.get_omnibox_focused() {
                self.ui.invoke_focus_page();
            }
            self.shell().set_tooltip("".into());
        }
        self.show_panes();
        self.sync();
        self.next_prompt();
        if changed {
            // The bar keeps its text while it has the focus; now it has not.
            later(Duration::ZERO, App::sync_page);
        }
    }

    pub(super) fn select_neighbour(&self, step: i32) {
        let next = self.strip.borrow().neighbour(step);
        if let Some(id) = next {
            self.select(id);
        }
    }

    pub(super) fn select_number(&self, number: usize) {
        let id = {
            let strip = self.strip.borrow();
            if number == 9 { strip.tabs.last() } else { strip.tabs.get(number - 1) }.map(|t| t.id)
        };
        if let Some(id) = id {
            self.select(id);
        }
    }

    /// Load `url` in the active tab, or in a new one for addresses pages may not replace.
    pub(super) fn navigate(&self, id: TabId, url: &str) {
        let view = {
            let mut strip = self.strip.borrow_mut();
            let Some(tab) = strip.get_mut(id) else { return };
            tab.url = url.to_string();
            tab.crashed = false;
            tab.view.clone()
        };
        match view {
            Some(view) => view.load(url),
            None => self.show_panes(),
        }
        self.sync();
    }

    pub(super) fn duplicate(&self, id: TabId) {
        let copy = self.strip.borrow().get(id).map(|t| Tab { opener: Some(id), title: t.title.clone(), icon: t.icon.clone(), ..Tab::new(&t.url) });
        if let Some(tab) = copy {
            self.add_tab(tab, true);
        }
    }

    // ---------------- Closing ----------------

    pub(super) fn close_tab(&self, id: TabId) {
        let view = {
            let mut strip = self.strip.borrow_mut();
            let Some(tab) = strip.get_mut(id) else { return };
            if std::mem::replace(&mut tab.closing, true) {
                // Asked twice: the user means it.
                tab.crashed = true;
            }
            tab.view.clone().filter(|v| !tab.crashed && v.browser().is_some())
        };
        match view {
            None => self.drop_tab(id),
            Some(view) => {
                view.request_close();
                later(CLOSE_TIMEOUT, move |app| {
                    let stuck = app.strip.borrow().get(id).is_some_and(|t| t.closing) && !app.has_prompt_for(view.id);
                    if stuck {
                        app.drop_tab(id);
                    }
                });
            }
        }
    }

    /// The user chose to stay on the page.
    pub(super) fn keep_tab(&self, view: ViewId) {
        if let Some(tab) = self.strip.borrow_mut().by_view(view) {
            tab.closing = false;
        }
    }

    /// Remove a tab; its page is gone or is closed now.
    pub(super) fn drop_tab(&self, id: TabId) {
        let Some((index, tab, next)) = self.strip.borrow_mut().remove(id) else { return };
        let closes_window = next.is_none() && strip::last_tab_closes_window(self.is_app(), self.services.config().general.close_window_with_last_tab);
        // Before anything below can redraw the strip.
        if !closes_window && !self.quitting.get() {
            self.animate_close(id);
        }
        if let Some(view) = &tab.view {
            self.forget_view(view.id);
            view.close();
        }
        if !tab.url.starts_with("prism://newtab") && tab.url != "about:blank" {
            let saved = SavedTab { url: tab.url.clone(), title: tab.title.clone(), pinned: tab.pinned, muted: tab.muted, group: tab.group };
            let mut closed = self.closed.borrow_mut();
            closed.push(Closed { tab: saved, index });
            if closed.len() > CLOSED_LIMIT {
                closed.remove(0);
            }
        }
        if self.quitting.get() {
            return;
        }
        let was_active = self.strip.borrow().active == id;
        match next {
            None if closes_window => self.quit(),
            None => self.new_tab(),
            Some(next) if was_active => self.select(next),
            Some(_) => {
                self.show_panes();
                self.sync();
            }
        }
    }

    /// Everything kept for a page that is gone.
    pub(super) fn forget_view(&self, view: ViewId) {
        self.services.media.forget(view);
        self.services.userscripts.forget(view);
        crate::hid::bridge::context_gone(view, None);
        self.logins.borrow_mut().remove(&view);
        super::passwords::page_gone(view);
        self.shown.borrow_mut().retain(|v| *v != view);
        self.forget_prompts(view);
    }

    pub(super) fn close_others(&self, keep: TabId, after_only: bool) {
        let ids: Vec<TabId> = {
            let strip = self.strip.borrow();
            let from = strip.index(keep).unwrap_or(0);
            strip.tabs.iter().enumerate().filter(|(i, t)| t.id != keep && !t.pinned && (!after_only || *i > from)).map(|(_, t)| t.id).collect()
        };
        self.select(keep);
        ids.into_iter().for_each(|id| self.close_tab(id));
    }

    pub(super) fn reopen_closed(&self) {
        let Some(closed) = self.closed.borrow_mut().pop() else {
            self.toast("There is no closed tab to bring back.");
            return;
        };
        let SavedTab { url, title, pinned, muted, group } = closed.tab;
        let group = group.filter(|g| self.strip.borrow().group(*g).is_some());
        // Back where it was, before the strip is drawn: only its own row animates.
        self.add_tab_at(Tab { title, pinned, muted, group, ..Tab::new(&url) }, true, Some(closed.index));
    }

    // ---------------- Changing ----------------

    pub(super) fn change(&self, id: TabId, f: impl FnOnce(&mut Tab)) {
        {
            let mut strip = self.strip.borrow_mut();
            if let Some(tab) = strip.get_mut(id) {
                f(tab);
            }
            strip.tidy();
        }
        self.sync();
    }

    pub(super) fn set_muted(&self, id: TabId, muted: bool) {
        let view = self.strip.borrow().get(id).and_then(|t| t.view.clone());
        if let Some(view) = view {
            view.set_muted(muted);
        }
        self.change(id, |t| t.muted = muted);
    }

    pub(super) fn apply_zoom(&self, id: TabId) {
        let target = self.strip.borrow().get(id).and_then(|t| Some((t.view.clone()?, t.url.clone())));
        if let Some((view, url)) = target {
            view.set_zoom(self.services.sites.zoom(&url, self.services.config().appearance.default_zoom));
        }
    }

    /// One step in (+1), out (−1) or back to the default (0).
    pub(super) fn zoom(&self, step: i32) {
        let Some((id, url)) = self.strip.borrow().active_tab().map(|t| (t.id, t.url.clone())) else { return };
        let default = self.services.config().appearance.default_zoom;
        let host = services::host_of(&url);
        let levels = crate::config::ZOOM_LEVELS;
        let current = self.services.sites.zoom(&url, default);
        let wanted = match step {
            0 => default,
            s if s > 0 => levels.into_iter().find(|z| *z > current + 0.001).unwrap_or(current),
            _ => levels.into_iter().rev().find(|z| *z < current - 0.001).unwrap_or(current),
        };
        let value = ((wanted - default).abs() > 0.001).then(|| wanted.to_string());
        self.services.sites.set(&host, crate::sites::ZOOM, value.as_deref());
        self.apply_zoom(id);
        self.sync_page();
    }

    /// Show `id` and the active tab side by side; without a partner, a new tab.
    pub(super) fn split_with(&self, id: Option<TabId>) {
        let active = self.strip.borrow().active;
        let right = match id.filter(|id| *id != active) {
            Some(id) => id,
            None => {
                let new = self.strip.borrow_mut().insert(Tab { opener: Some(active), ..Tab::new(NEW_TAB) });
                self.animate_open(new);
                new
            }
        };
        self.strip.borrow_mut().split = Some((active, right));
        self.select(right);
    }

    pub(super) fn unsplit(&self) {
        self.strip.borrow_mut().split = None;
        self.show_panes();
        self.sync();
    }

    pub(super) fn move_tab(&self, id: TabId, delta: i32) {
        self.strip.borrow_mut().move_row(id, delta);
        self.sync();
        // Only now may the strip drop its drag offsets, or the old order would flash.
        self.ui.global::<TabDrag>().invoke_finish();
    }

    // ---------------- Sleeping ----------------

    pub(super) fn start_sleep_timer(&self) {
        later(Duration::from_secs(30), |app| {
            app.let_tabs_sleep();
            app.start_sleep_timer();
        });
    }

    pub(super) fn let_tabs_sleep(&self) {
        let config = self.services.config();
        if !config.tabs.tab_sleep_enabled {
            return;
        }
        let shown = self.shown.borrow().clone();
        let tired: Vec<TabId> = self
            .strip
            .borrow()
            .tabs
            .iter()
            .filter(|t| idle_for_sleep(t, &config.tabs))
            .filter(|t| t.view.as_ref().is_some_and(|v| !shown.contains(&v.id) && !self.services.media.is_audible(v.id)))
            .map(|t| t.id)
            .collect();
        tired.into_iter().for_each(|id| self.put_to_sleep(id, false));
    }

    /// Free the memory of a tab. Unless `forced`, a half-filled form keeps it awake.
    pub(super) fn put_to_sleep(&self, id: TabId, forced: bool) {
        let view = self.strip.borrow().get(id).and_then(|t| t.view.clone());
        let Some(view) = view.filter(|v| !self.shown.borrow().contains(&v.id)) else { return };
        let view_id = view.id;
        view.eval_isolated(format!("[{HAS_INPUT}, scrollX, scrollY]"), move |state| {
            on_view(view_id, move |app| {
                let state = state.unwrap_or_default();
                // Visibility, audio and the sleep policy may change during the form check.
                if app.shown.borrow().contains(&view_id) || (!forced && (state[0] == true || app.services.media.is_audible(view_id))) {
                    return;
                }
                let view = app.strip.borrow_mut().get_mut(id).and_then(|tab| {
                    if tab.view.as_ref()?.id != view_id || (!forced && !idle_for_sleep(tab, &app.services.config().tabs)) {
                        return None;
                    }
                    tab.scroll = state[1].as_f64().zip(state[2].as_f64()).filter(|s| *s != (0.0, 0.0));
                    tab.view.take()
                });
                if let Some(view) = view {
                    app.forget_view(view.id);
                    view.close();
                }
                app.sync();
            });
        });
    }

    // ---------------- Asked for by extensions ----------------

    pub fn change_tab(&self, view: ViewId, url: Option<String>, active: Option<bool>, muted: Option<bool>, pinned: Option<bool>) {
        let Some(id) = self.strip.borrow_mut().by_view(view).map(|t| t.id) else { return };
        if let Some(url) = url {
            self.navigate(id, &url);
        }
        if let Some(muted) = muted {
            self.set_muted(id, muted);
        }
        if let Some(pinned) = pinned {
            self.change(id, |t| t.pinned = pinned);
        }
        if active == Some(true) {
            self.select(id);
        }
    }

    pub fn close_view(&self, view: ViewId) {
        let id = self.strip.borrow_mut().by_view(view).map(|t| t.id);
        if let Some(id) = id {
            self.close_tab(id);
        }
    }

    pub fn reload_view(&self, view: ViewId) {
        if let Some(view) = self.views().into_iter().find(|v| v.id == view) {
            view.with_host(|browser, _| cef::ImplBrowser::reload(browser));
        }
    }

    pub fn duplicate_view(&self, view: ViewId) {
        let id = self.strip.borrow_mut().by_view(view).map(|t| t.id);
        if let Some(id) = id {
            self.duplicate(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_sleep_rechecks_live_settings_and_tab_state() {
        let mut tab = Tab::new("https://example.test");
        tab.last_used -= Duration::from_secs(20 * 60);
        let mut settings = Tabs::default();
        assert!(!idle_for_sleep(&tab, &settings));
        settings.tab_sleep_timeout_minutes = 15;
        assert!(idle_for_sleep(&tab, &settings));
        settings.tab_sleep_enabled = false;
        assert!(!idle_for_sleep(&tab, &settings));
        settings.tab_sleep_enabled = true;
        assert!(idle_for_sleep(&tab, &settings));
        settings.tab_sleep_timeout_minutes = 60;
        assert!(!idle_for_sleep(&tab, &settings));
        settings.tab_sleep_timeout_minutes = 5;
        tab.pinned = true;
        assert!(!idle_for_sleep(&tab, &settings));
        tab.pinned = false;
        tab.last_used = Instant::now();
        assert!(!idle_for_sleep(&tab, &settings));
    }
}
