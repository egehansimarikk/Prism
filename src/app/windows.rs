//! The windows of this process: at most one full browser window, and one per
//! installed app that is open. They share the profile and Chromium.
//!
//! Every entry into an [`App`] goes through [`enter`], so that work it schedules
//! comes back to the same window.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use super::App;
use crate::cef_engine::ViewId;

thread_local! {
    static WINDOWS: RefCell<Vec<Rc<App>>> = const { RefCell::new(Vec::new()) };
    /// The window whose code is running; 0 = none.
    static CURRENT: Cell<u32> = const { Cell::new(0) };
}

/// Run `f` as this window.
pub(super) fn enter<T>(app: &App, f: impl FnOnce(&App) -> T) -> T {
    let before = CURRENT.replace(app.id);
    let result = f(app);
    CURRENT.set(before);
    result
}

pub(super) fn add(app: Rc<App>) {
    WINDOWS.with(|w| w.borrow_mut().push(app));
}

pub(super) fn remove(id: u32) {
    let gone = WINDOWS.with(|w| {
        let mut windows = w.borrow_mut();
        let at = windows.iter().position(|a| a.id == id)?;
        Some(windows.remove(at))
    });
    drop(gone);
}

/// All windows that are not on their way out.
pub(super) fn all() -> Vec<Rc<App>> {
    WINDOWS.with(|w| w.borrow().iter().filter(|a| !a.quitting.get()).cloned().collect())
}

fn find(id: u32) -> Option<Rc<App>> {
    WINDOWS.with(|w| w.borrow().iter().find(|a| a.id == id).cloned())
}

/// The browser window if there is one, else any window.
pub(super) fn main() -> Option<Rc<App>> {
    let all = all();
    all.iter().find(|a| !a.is_app()).or_else(|| all.first()).cloned()
}

pub(super) fn owner(view: ViewId) -> Option<Rc<App>> {
    all().into_iter().find(|a| a.owns(view))
}

/// Run `f` in window `id`, if it still exists.
pub(super) fn with_window<T>(id: u32, f: impl FnOnce(&App) -> T) -> Option<T> {
    let app = find(id)?;
    Some(enter(&app, f))
}

fn queue(f: impl FnOnce() + Send + 'static) {
    let _ = slint::invoke_from_event_loop(f);
}

/// Run `f` later on the UI thread: in the window this was called from, or, from
/// another thread, in the main window.
pub fn on_ui_thread(f: impl FnOnce(&App) + Send + 'static) {
    let id = CURRENT.get();
    queue(move || {
        if find(id).is_some() {
            with_window(id, f);
        } else if let Some(app) = main() {
            enter(&app, f);
        }
    });
}

/// Run `f` in the window that shows `view`; dropped if the page is gone.
pub fn on_view(view: ViewId, f: impl FnOnce(&App) + Send + 'static) {
    queue(move || {
        if let Some(app) = owner(view) {
            enter(&app, f);
        }
    });
}

/// Run `f` in window `id` once the current event is finished.
pub(super) fn on_window(id: u32, f: impl FnOnce(&App) + 'static + Send) {
    queue(move || {
        with_window(id, f);
    });
}

/// Something every window shows has changed.
pub fn on_every_window(f: impl Fn(&App) + Send + 'static) {
    queue(move || {
        for app in all() {
            enter(&app, &f);
        }
    });
}

/// Run `f` once the current event is finished, in the same window.
pub(super) fn later(delay: Duration, f: impl FnOnce(&App) + 'static) {
    let id = CURRENT.get();
    slint::Timer::single_shot(delay, move || {
        if id == 0 {
            if let Some(app) = main() {
                enter(&app, f);
            }
        } else {
            with_window(id, f);
        }
    });
}
