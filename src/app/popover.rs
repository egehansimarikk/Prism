//! The floating popover window (Downloads, main menu, Site Info, autocomplete).
//!
//! The page is a native WebKitGTK child of the main window and covers anything
//! Slint draws there. These popovers are therefore drawn in a second Slint
//! window, `PopoverWindow`, which is created as a borderless, transparent X11
//! **override-redirect** window of type `_NET_WM_WINDOW_TYPE_DROPDOWN_MENU`:
//!
//! * X stacks it above the main window and its webview, so the page stays
//!   mapped and visible (full-page Settings/Library still unmap it);
//! * the window manager never gives it keyboard focus, so the omnibox keeps
//!   focus while autocomplete is open, and Esc reaches the main window;
//! * the WM does not place it either: [`App::sync_popover`] positions it in
//!   screen coordinates under its toolbar anchor every tick while it is open,
//!   so it follows the main window when that moves or resizes. Mapping does
//!   not restack an X window, so it is raised explicitly each time it shows.
//!
//! The window is ARGB with a transparent margin for the card's shadow. On an
//! X11 session without a compositing manager that margin would be black, so
//! there it shrinks to nothing and the window is opaque (`composited`).
//!
//! "Click outside" is reported from three places: the chrome's dismiss layer
//! (`close-popovers`), WebKit (`EngineEvent::PagePointerDown`), and the main
//! window losing focus (a winit `Focused(false)`, e.g. Alt+Tab).

use std::cell::Cell;

use std::ffi::c_ulong;

use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::platform::x11::{WindowAttributesExtX11, WindowType};
use slint::winit_030::winit::window::WindowAttributes;
use slint::{ComponentHandle, PhysicalPosition};
use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::App;
use crate::{AppWindow, PopoverWindow};

/// Gap between the toolbar and a right-aligned popover (Downloads, menu).
const TOOLBAR_GAP: f32 = 4.0;
/// Right margin of a right-aligned popover.
const RIGHT_MARGIN: f32 = 12.0;
/// Gap between the omnibox and Site Info / autocomplete.
const OMNIBOX_GAP: f32 = 6.0;

thread_local! {
    /// Set while [`create`] builds the popover window, for [`window_attributes`].
    static CREATING_POPOVER: Cell<bool> = const { Cell::new(false) };
}

/// winit attributes hook for every Slint window (installed in `main.rs`).
/// Only the popover window is changed.
pub fn window_attributes(attributes: WindowAttributes) -> WindowAttributes {
    if !CREATING_POPOVER.get() {
        return attributes;
    }
    attributes
        .with_override_redirect(true)
        .with_x11_window_type(vec![WindowType::DropdownMenu])
        .with_decorations(false)
        .with_resizable(false)
        .with_active(false)
}

/// Create the (hidden) popover window. Must run on the UI thread after the
/// backend is selected.
pub fn create() -> Result<PopoverWindow, slint::PlatformError> {
    CREATING_POPOVER.set(true);
    let created = PopoverWindow::new();
    if let Ok(popover) = &created {
        // The window adapter (and with it the attributes hook) is created
        // lazily on first access: make sure that happens under the flag.
        let _ = popover.window().scale_factor();
    }
    CREATING_POPOVER.set(false);
    created
}

impl App {
    /// Show, move or hide the popover window to match `AppWindow.popover-kind`.
    /// Returns true on the tick a popover closed.
    pub(super) fn sync_popover(&self, ui: &AppWindow) -> bool {
        let kind = ui.get_popover_kind();
        let popover = &self.popover;
        let shown = self.popover_shown.get();
        if kind == 0 {
            if shown == 0 {
                return false;
            }
            let _ = popover.hide();
            popover.set_kind(0);
            self.popover_shown.set(0);
            self.popover_position.set(None);
            return true;
        }

        // Main-window state the popover content shows.
        macro_rules! mirror {
            ($($get:ident => $set:ident),* $(,)?) => {
                $(let value = ui.$get(); if popover.$get() != value { popover.$set(value); })*
            };
        }
        mirror!(
            get_zoom_percent => set_zoom_percent,
            get_container_active => set_container_active,
            get_update_available => set_update_available,
            get_page_secure => set_page_secure,
            get_selected_suggestion => set_selected_suggestion,
        );
        let anchor_width = ui.get_omnibox_width();
        if popover.get_anchor_width() != anchor_width {
            popover.set_anchor_width(anchor_width);
        }
        if popover.get_kind() != kind {
            popover.set_kind(kind);
        }

        if let Some(position) = self.popover_anchor(ui, kind) {
            if self.popover_position.get() != Some(position) {
                popover.window().set_position(position);
                self.popover_position.set(Some(position));
            }
        }
        if shown == 0 {
            let composited = self.engine.borrow().compositing_active();
            if popover.get_composited() != composited {
                popover.set_composited(composited);
            }
            if let Err(err) = popover.show() {
                eprintln!("prism: could not show the popover window: {err}");
            }
            if let Some(xid) = x11_window_id(popover.window()) {
                self.engine.borrow().raise_window(xid);
            }
        }
        self.popover_shown.set(kind);
        false
    }

    /// Screen position (physical pixels) of the popover window for `kind`.
    fn popover_anchor(&self, ui: &AppWindow, kind: i32) -> Option<PhysicalPosition> {
        let window = ui.window();
        // Client-area origin on the X root window (a round trip; only while a popover is open).
        let origin = window.with_winit_window(|w| w.inner_position().ok()).flatten()?;
        let scale = window.scale_factor();
        let popover = &self.popover;
        let (card_x, card_y) = match kind {
            // Right-aligned under the toolbar buttons.
            1 | 2 => (
                window.size().width as f32 / scale - RIGHT_MARGIN - popover.get_card_width(),
                ui.get_toolbar_bottom() + TOOLBAR_GAP,
            ),
            // Left-aligned under the omnibox.
            _ => (ui.get_omnibox_x(), ui.get_omnibox_bottom() + OMNIBOX_GAP),
        };
        // The card sits inside a transparent margin (room for its shadow).
        let x = (card_x - popover.get_card_left()) * scale;
        let y = (card_y - popover.get_card_top()) * scale;
        Some(PhysicalPosition::new(origin.x + x.round() as i32, origin.y + y.round() as i32))
    }
}

/// The X11 window id behind a Slint window (None before it is created).
pub fn x11_window_id(window: &slint::Window) -> Option<c_ulong> {
    match window.window_handle().window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => Some(h.window as c_ulong),
        RawWindowHandle::Xcb(h) => Some(h.window.get() as c_ulong),
        _ => None,
    }
}
