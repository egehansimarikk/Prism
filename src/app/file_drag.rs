//! Files dragged from outside: onto a page they are the page's (upload fields,
//! drop zones), onto the rest of the window they open in tabs.
//!
//! On Wayland they come from `system::wayland_dnd`; on X11 from winit, which
//! names the files but not the place, so the pointer is asked for.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use smithay_clipboard::dnd::Drag;

use slint::ComponentHandle;
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use slint::winit_030::{WinitWindowAccessor, winit};
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::rust_connection::RustConnection;

use super::{App, on_ui_thread, windows};
use crate::cef_engine::{View, drag};
use crate::system::file_drag::{FileDrag, dnd_log, parse_uri_list};
use crate::ui::Popover;

/// How often the pointer is asked for while files hover on X11.
const X11_POLL: Duration = Duration::from_millis(30);
/// The bar over each half of a split view, and the divider between them.
const PANE_BAR: f32 = 36.0;
const DIVIDER: f32 = 8.0;

thread_local! {
    /// Set once the window system is known.
    static STARTED: Cell<bool> = const { Cell::new(false) };
}

/// A window's drag state.
#[derive(Default)]
pub struct State {
    /// The page the drag is currently over.
    over: Option<View>,
    /// X11: files named so far while hovering, and those dropped.
    hovered: Vec<PathBuf>,
    dropped: Vec<PathBuf>,
    poll: slint::Timer,
    x11: Option<RustConnection>,
}

/// Once a window exists, see which window system it is on. On Wayland the drags
/// come from the clipboard's data device (`vendor/smithay-clipboard`).
fn listen(window: &winit::window::Window) {
    if STARTED.replace(true) {
        return;
    }
    let handle = window.display_handle().map(|h| h.as_raw());
    if !matches!(handle, Ok(RawDisplayHandle::Wayland(_))) {
        dnd_log!("backend: X11 ({handle:?}); drags come from winit");
        return;
    }
    dnd_log!("backend: Wayland; drags come from the clipboard's wl_data_device");
    smithay_clipboard::dnd::set_handler(|drag| {
        let (surface, event) = match drag {
            Drag::Over { surface, x, y, uri_list } => (surface, FileDrag::Over { x, y, files: files(&uri_list) }),
            Drag::Leave { surface } => (surface, FileDrag::Leave),
            Drag::Drop { surface, x, y, uri_list } => (surface, FileDrag::Drop { x, y, files: files(&uri_list) }),
        };
        let _ = slint::invoke_from_event_loop(move || deliver(surface, event));
    });
}

/// The files of a `text/uri-list` that are there.
fn files(uri_list: &str) -> Arc<[PathBuf]> {
    let (files, missing): (Vec<_>, Vec<_>) = parse_uri_list(uri_list).into_iter().partition(|p| p.exists());
    if !missing.is_empty() {
        dnd_log!("not found on disk, left out: {missing:?}");
    }
    files.into()
}

/// Hand a Wayland drag to the window whose surface it is over.
fn deliver(surface: usize, event: FileDrag) {
    let on = |app: &App| {
        app.ui.window().with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Wayland(handle)) => handle.surface.as_ptr() as usize == surface,
            _ => false,
        })
    };
    let Some(app) = windows::all().into_iter().find(|app| on(app) == Some(true)) else {
        dnd_log!("no window has surface {surface:#x}");
        return;
    };
    windows::enter(&app, |app| app.file_drag(event));
}

/// Where the pages are, in logical window pixels.
#[derive(Debug, Clone, Copy)]
struct Pages {
    origin: (f32, f32),
    sizes: [(f32, f32); 2],
    split: bool,
    /// The pane a full-screen page is in, if one is.
    fullscreen: Option<usize>,
}

/// The pane at a window position, and the position within its page.
fn page_at(x: f32, y: f32, pages: Pages) -> Option<(usize, f32, f32)> {
    let (left, top) = pages.origin;
    let inside = |surface: usize, left: f32, top: f32| {
        let (width, height) = pages.sizes[surface];
        let (x, y) = (x - left, y - top);
        (x >= 0.0 && y >= 0.0 && x < width && y < height).then_some((surface, x, y))
    };
    match (pages.fullscreen, pages.split) {
        (Some(surface), _) => inside(surface, left, top),
        (None, false) => inside(0, left, top),
        (None, true) => inside(0, left, top + PANE_BAR)
            .or_else(|| inside(1, left + pages.sizes[0].0 + DIVIDER, top + PANE_BAR)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Leaves the page that had the drag.
    Leave,
    Enter,
    Over,
    Drop,
}

/// What Chromium has to hear when the drag is now over page `hit` while page
/// `held` has it. A drop nobody saw hovering gets the whole sequence.
fn steps<T: PartialEq>(held: Option<T>, hit: Option<T>, dropped: bool) -> Vec<Step> {
    let mut steps = Vec::new();
    let same = held == hit;
    if held.is_some() && !same {
        steps.push(Step::Leave);
    }
    if hit.is_some() {
        if !same {
            steps.push(Step::Enter);
        }
        steps.push(Step::Over);
        if dropped {
            steps.push(Step::Drop);
        }
    }
    steps
}

impl App {
    pub(super) fn file_drag_event(&self, event: &WindowEvent) {
        if !STARTED.get() {
            on_ui_thread(|app| {
                app.ui.window().with_winit_window(listen);
            });
        }
        match event {
            WindowEvent::HoveredFile(path) => {
                dnd_log!("winit HoveredFile {path:?}");
                let first = {
                    let mut state = self.file_drag.borrow_mut();
                    state.hovered.push(path.clone());
                    state.hovered.len() == 1
                };
                if first {
                    let id = self.id;
                    self.file_drag.borrow().poll.start(slint::TimerMode::Repeated, X11_POLL, move || {
                        windows::with_window(id, App::x11_drag_over);
                    });
                }
            }
            WindowEvent::HoveredFileCancelled => {
                dnd_log!("winit HoveredFileCancelled");
                self.end_x11_hover();
                on_ui_thread(|app| app.file_drag(FileDrag::Leave));
            }
            WindowEvent::DroppedFile(path) => {
                dnd_log!("winit DroppedFile {path:?}");
                let first = {
                    let mut state = self.file_drag.borrow_mut();
                    state.dropped.push(path.clone());
                    state.dropped.len() == 1
                };
                // winit names one file per event: handle them together afterwards.
                if first {
                    on_ui_thread(App::x11_drop);
                }
            }
            _ => {}
        }
    }

    fn end_x11_hover(&self) {
        let mut state = self.file_drag.borrow_mut();
        state.poll.stop();
        state.hovered.clear();
    }

    fn x11_drag_over(&self) {
        let files = self.file_drag.borrow().hovered.as_slice().into();
        if let Some((x, y)) = self.x11_pointer() {
            self.file_drag(FileDrag::Over { x, y, files });
        }
    }

    fn x11_drop(&self) {
        self.end_x11_hover();
        let files = std::mem::take(&mut self.file_drag.borrow_mut().dropped).into();
        // Without a position it counts as dropped on the window itself.
        let (x, y) = self.x11_pointer().unwrap_or((-1.0, -1.0));
        self.file_drag(FileDrag::Drop { x, y, files });
    }

    /// The pointer within this X11 window, in winit's logical pixels.
    fn x11_pointer(&self) -> Option<(f64, f64)> {
        let (window, scale) = self.ui.window().with_winit_window(|w| {
            let id = match w.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Xlib(handle)) => u32::try_from(handle.window).ok(),
                Ok(RawWindowHandle::Xcb(handle)) => Some(handle.window.get()),
                _ => None,
            };
            id.map(|id| (id, w.scale_factor()))
        })??;
        let mut state = self.file_drag.borrow_mut();
        if state.x11.is_none() {
            state.x11 = x11rb::connect(None).ok().map(|c| c.0);
        }
        let at = state.x11.as_ref()?.query_pointer(window).ok()?.reply().ok()?;
        Some((f64::from(at.win_x) / scale, f64::from(at.win_y) / scale))
    }

    fn pages(&self) -> Pages {
        let shell = self.shell();
        let split = self.strip.borrow().panes().len() > 1;
        let sizes = self.sizes.get();
        Pages {
            origin: (self.ui.get_page_x(), self.ui.get_page_y()),
            sizes: [sizes[0], sizes[1]],
            split,
            fullscreen: shell.get_fullscreen().then(|| if split { shell.get_focused_pane().max(0) as usize } else { 0 }),
        }
    }

    /// One step of a drag over this window.
    pub(super) fn file_drag(&self, event: FileDrag) {
        let (at, files, dropped) = match event {
            FileDrag::Over { x, y, files } => ((x, y), files, false),
            FileDrag::Drop { x, y, files } => ((x, y), files, true),
            FileDrag::Leave => {
                if let Some(view) = self.file_drag.borrow_mut().over.take() {
                    drag::leave(&view);
                }
                return;
            }
        };
        if dropped {
            dnd_log!("drop at window {:.0},{:.0}: {files:?}", at.0, at.1);
        }
        if self.modal() {
            dnd_log!("a dialog is open; the drag is ignored");
            return;
        }
        // A menu would be between the pointer and the page.
        if self.shell().get_popover() != Popover::None {
            self.close_popover();
        }
        // The window system's logical pixels are not Slint's if Slint was told a scale of its own.
        let scale = self.ui.window().with_winit_window(|w| w.scale_factor()).unwrap_or(1.0);
        let k = scale / f64::from(self.ui.window().scale_factor());
        let hit = page_at((at.0 * k) as f32, (at.1 * k) as f32, self.pages())
            .and_then(|(surface, x, y)| self.view_at(surface).map(|view| (surface, view, x.round() as i32, y.round() as i32)));
        let held = self.file_drag.borrow_mut().over.take();
        let plan = steps(held.as_ref().map(|v| v.id), hit.as_ref().map(|h| h.1.id), dropped);
        match &hit {
            Some((surface, view, x, y)) => dnd_log!("pane {surface} (view {}) at {x},{y}: {plan:?}", view.id),
            None => dnd_log!("window {:.0},{:.0} is not on a page", at.0, at.1),
        }
        if let Some((surface, view, x, y)) = &hit {
            let prepared = drag::prepare(&files);
            if prepared.is_empty() {
                return;
            }
            for step in plan {
                match step {
                    Step::Leave => held.iter().for_each(drag::leave),
                    Step::Enter => drag::enter(view, prepared.clone(), *x, *y),
                    Step::Over => drag::over(view, *x, *y),
                    Step::Drop => drag::drop_at(view, *x, *y),
                }
            }
            if dropped {
                self.page_pressed(*surface);
            } else {
                self.file_drag.borrow_mut().over = Some(view.clone());
            }
        } else {
            held.iter().for_each(drag::leave);
            if dropped && !self.is_app() {
                for url in files.iter().filter_map(|p| url::Url::from_file_path(p).ok()) {
                    self.open_tab(url.as_str(), true);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages(split: bool) -> Pages {
        // Sidebar 260 px wide, toolbar and bookmarks bar 120 px tall.
        Pages { origin: (260.0, 120.0), sizes: [(500.0, 600.0), (492.0, 600.0)], split, fullscreen: None }
    }

    #[test]
    fn window_positions_become_page_positions() {
        assert_eq!(page_at(270.0, 130.0, pages(false)), Some((0, 10.0, 10.0)));
        assert_eq!(page_at(259.0, 400.0, pages(false)), None, "on the sidebar");
        assert_eq!(page_at(400.0, 119.0, pages(false)), None, "on the bars");
        assert_eq!(page_at(760.0, 400.0, pages(false)), None, "past the right edge");
        assert_eq!(page_at(270.0, 166.0, pages(true)), Some((0, 10.0, 10.0)), "below the pane's own bar");
        assert_eq!(page_at(270.0, 130.0, pages(true)), None, "on the pane's bar");
        assert_eq!(page_at(763.0, 166.0, pages(true)), None, "on the divider");
        assert_eq!(page_at(778.0, 166.0, pages(true)), Some((1, 10.0, 10.0)));
        let full = Pages { origin: (0.0, 0.0), sizes: [(1280.0, 800.0); 2], split: true, fullscreen: Some(1) };
        assert_eq!(page_at(5.0, 6.0, full), Some((1, 5.0, 6.0)));
    }

    #[test]
    fn chromium_gets_a_complete_sequence() {
        use Step::*;
        assert_eq!(steps(None, Some(1), false), [Enter, Over]);
        assert_eq!(steps(Some(1), Some(1), false), [Over]);
        assert_eq!(steps(Some(1), Some(2), false), [Leave, Enter, Over]);
        assert_eq!(steps(Some(1), None, false), [Leave]);
        assert_eq!(steps(Some(1), Some(1), true), [Over, Drop]);
        assert_eq!(steps(None, Some(1), true), [Enter, Over, Drop], "a drop without hover events");
        assert_eq!(steps::<u32>(None, None, true), []);
    }
}
