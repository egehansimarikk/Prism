//! Keyboard, pointer and input method: to Prism's shortcuts or to the page.

use std::time::{Duration, Instant};

use cef::{ImplBrowser, ImplBrowserHost};
use slint::ComponentHandle;
use slint::language::{PointerEventButton, PointerEventKind};
use slint::winit_030::winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta, WindowEvent};
use slint::winit_030::winit::keyboard::{Key, ModifiersState, NamedKey};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};

use super::{App, on_ui_thread, windows};
use crate::cef_engine::input::{self, Button, CONTROL, SHIFT};
use crate::system::clipboard;
use crate::ui::{Popover, Shell};

const DOUBLE_CLICK: Duration = Duration::from_millis(500);

pub struct Input {
    modifiers: ModifiersState,
    /// Pressed mouse buttons, as CEF flags.
    buttons: u32,
    last_click: Option<(Instant, f32, f32, Button, i32)>,
    /// The last wheel event came from a wheel with notches.
    notched: bool,
    /// Last pointer position in the page.
    pub pointer: (f32, f32),
    /// Last pointer position in the window, logical pixels.
    pub window_pointer: (f32, f32),
    pub window_focused: bool,
    /// F11, as opposed to a page's own full screen.
    pub fullscreen: bool,
}

impl Default for Input {
    fn default() -> Self {
        Self {
            modifiers: ModifiersState::empty(),
            buttons: 0,
            last_click: None,
            notched: true,
            pointer: (0.0, 0.0),
            window_pointer: (0.0, 0.0),
            window_focused: true,
            fullscreen: false,
        }
    }
}

/// The command a key combination stands for.
fn shortcut(event: &KeyEvent, m: ModifiersState) -> Option<&'static str> {
    if m.super_key() {
        return None;
    }
    let (ctrl, shift, alt) = (m.control_key(), m.shift_key(), m.alt_key());
    if let Key::Named(key) = &event.logical_key {
        return Some(match (key, ctrl, shift, alt) {
            (NamedKey::F3, false, false, false) => "find-next",
            (NamedKey::F3, false, true, false) => "find-previous",
            (NamedKey::F5, false, false, false) => "reload",
            (NamedKey::F5, true, _, false) | (NamedKey::F5, false, true, false) => "reload-hard",
            (NamedKey::F6, false, false, false) => "focus-omnibox",
            (NamedKey::F11, false, false, false) => "fullscreen",
            (NamedKey::F12, false, false, false) => "devtools",
            (NamedKey::ArrowLeft, false, false, true) => "back",
            (NamedKey::ArrowRight, false, false, true) => "forward",
            (NamedKey::Home, false, false, true) => "home",
            (NamedKey::Tab, true, false, false) | (NamedKey::PageDown, true, false, false) => "next-tab",
            (NamedKey::Tab, true, true, false) | (NamedKey::PageUp, true, false, false) => "previous-tab",
            (NamedKey::F4, true, false, false) => "close-tab",
            (NamedKey::Delete, true, true, false) => "clear-data",
            (NamedKey::BrowserBack, ..) => "back",
            (NamedKey::BrowserForward, ..) => "forward",
            (NamedKey::BrowserRefresh, ..) => "reload",
            _ => return None,
        });
    }
    if !ctrl {
        return (alt && !shift && input::virtual_key(event.physical_key, &event.logical_key) == i32::from(b'D')).then_some("focus-omnibox");
    }
    let code = input::virtual_key(event.physical_key, &event.logical_key);
    let key = char::from_u32(code as u32)?;
    // The keys' positions, for layouts where they type something else.
    let (plus, minus) = (matches!(code, 0xBB | 0x6B), matches!(code, 0xBD | 0x6D));
    let typed = event.logical_key.to_text().unwrap_or_default();
    Some(match (key, shift, alt) {
        _ if !alt && (plus || typed == "+") => "zoom-in",
        _ if !alt && (minus || typed == "-") => "zoom-out",
        ('0' | '\u{60}', false, false) => "zoom-reset",
        ('R', false, true) => "reader",
        (_, _, true) => return None,
        ('T', false, _) => "new-tab",
        ('T', true, _) => "reopen-tab",
        ('N', false, _) => "new-tab",
        ('W', false, _) => "close-tab",
        ('W', true, _) | ('Q', false, _) => "quit",
        ('L' | 'K', false, _) => "focus-omnibox",
        ('R', false, _) => "reload",
        ('R', true, _) => "reload-hard",
        ('F', false, _) => "find",
        ('G', false, _) => "find-next",
        ('G', true, _) => "find-previous",
        ('D', false, _) => "bookmark",
        ('H', false, _) => "open-history",
        ('J', false, _) => "open-downloads",
        ('O', true, _) => "open-bookmarks",
        ('O', false, _) => "open-file",
        ('B', true, _) => "toggle-bookmarks-bar",
        ('E', true, _) => "toggle-vertical",
        ('A', true, _) => "search-tabs",
        ('U', false, _) => "view-source",
        ('S', false, _) => "save-page",
        ('S', true, _) => "screenshot",
        ('P', false, _) => "print",
        ('M', true, _) => "mute-tab",
        ('I' | 'J', true, _) => "devtools",
        ('\u{BC}', false, _) => "settings",
        ('\u{DC}', false, _) => "split",
        ('1', false, _) => "tab-1",
        ('2', false, _) => "tab-2",
        ('3', false, _) => "tab-3",
        ('4', false, _) => "tab-4",
        ('5', false, _) => "tab-5",
        ('6', false, _) => "tab-6",
        ('7', false, _) => "tab-7",
        ('8', false, _) => "tab-8",
        ('9', false, _) => "tab-9",
        _ => return None,
    })
}

fn is_modifier(key: &Key) -> bool {
    matches!(
        key,
        Key::Named(
            NamedKey::Control
                | NamedKey::Shift
                | NamedKey::Alt
                | NamedKey::AltGraph
                | NamedKey::Super
                | NamedKey::Meta
                | NamedKey::CapsLock
                | NamedKey::NumLock
        )
    )
}

impl App {
    pub(super) fn connect_ui(&self) {
        let window = self.ui.window();
        let id = self.id;
        window.on_winit_window_event(move |_, event| {
            windows::with_window(id, |app| app.window_event(event)).unwrap_or(EventResult::Propagate)
        });
        window.on_close_requested(move || {
            windows::on_window(id, App::quit);
            slint::CloseRequestResponse::KeepWindowShown
        });

        let shell = self.ui.global::<Shell>();
        // Through the event loop: callbacks can arrive while the UI is being updated.
        shell.on_command(move |name| windows::on_window(id, move |app| app.command(&name)));
        shell.on_tab_command(move |name, tab| windows::on_window(id, move |app| app.tab_command(&name, tab)));
        shell.on_item(move |name, item| windows::on_window(id, move |app| app.item(&name, &item)));
        shell.on_download_verify(move |download, expected| {
            windows::on_window(id, move |app| app.services.downloads.verify(download.into(), &expected))
        });
        shell.on_media_seek(move |view, seconds| windows::on_window(id, move |app| app.media_seek(view, seconds)));
        shell.on_navigate(move |text| windows::on_window(id, move |app| app.omnibox_entered(&text)));
        shell.on_navigate_pane(move |pane, text| windows::on_window(id, move |app| app.pane_entered(pane, &text)));
        shell.on_pane_command(move |pane, name| windows::on_window(id, move |app| app.pane_command(pane, &name)));
        shell.on_edited(move |text| windows::on_window(id, move |app| app.suggest(&text)));
        shell.on_choose_suggestion(move |index| windows::on_window(id, move |app| app.choose_suggestion(index)));
        shell.on_move_tab(move |tab, delta| windows::on_window(id, move |app| app.move_tab(tab, delta)));
        shell.on_filter_tabs(move |_| windows::on_window(id, App::sync_tabs));
        shell.on_set_permission(move |key, value| windows::on_window(id, move |app| app.set_permission(&key, value)));
        shell.on_bookmark_answer(move |save| windows::on_window(id, move |app| app.bookmark_answered(save)));
        shell.on_move_bookmark(move |bookmark, slot| {
            windows::on_window(id, move |app| app.drop_bookmark(i64::from(bookmark), slot.max(0) as usize));
        });
        shell.on_prompt_answer(move |yes| windows::on_window(id, move |app| app.prompt_answered(yes)));
        shell.on_install_answer(move |yes| windows::on_window(id, move |app| app.install_answer(yes)));
        shell.on_hid_answer(move |yes| windows::on_window(id, move |app| app.hid_answer(yes)));
        shell.on_hid_copy(move |text| windows::on_window(id, move |app| app.hid_copy(&text)));
        shell.on_rename_group(move |name| windows::on_window(id, move |app| app.rename_group(&name)));
        shell.on_find_changed(move || windows::on_window(id, |app| app.find(true, false)));
        shell.on_print_pdf(move |paper, landscape, margin| windows::on_window(id, move |app| app.print_pdf(paper, landscape, margin)));
        shell.on_resized(move |surface, width, height| windows::on_window(id, move |app| app.resized(surface.max(0) as usize, width, height)));
        // Pointer events go straight to the page: they only touch Chromium.
        shell.on_pointer(move |surface, kind, button, x, y| {
            windows::with_window(id, |app| app.pointer(surface.max(0) as usize, kind, button, x, y));
        });
        shell.on_scroll(move |surface, dx, dy, x, y| {
            windows::with_window(id, |app| app.scroll(surface.max(0) as usize, dx, dy, x, y));
        });
        shell.on_left(move |surface| {
            windows::with_window(id, |app| app.pointer_left(surface.max(0) as usize));
        });
    }

    fn flags(&self) -> u32 {
        let input = self.input.borrow();
        input::modifier_flags(input.modifiers) | input.buttons
    }

    fn window_event(&self, event: &WindowEvent) -> EventResult {
        self.file_drag_event(event);
        match event {
            WindowEvent::ModifiersChanged(modifiers) => self.input.borrow_mut().modifiers = modifiers.state(),
            WindowEvent::Focused(focused) => {
                self.input.borrow_mut().window_focused = *focused;
                if !focused {
                    self.input.borrow_mut().modifiers = ModifiersState::empty();
                }
                on_ui_thread(App::give_focus);
            }
            WindowEvent::Resized(_) => on_ui_thread(App::geometry_changed),
            WindowEvent::ScaleFactorChanged { .. } => on_ui_thread(App::scale_changed),
            WindowEvent::CursorMoved { position, .. } => {
                let at = position.to_logical::<f32>(f64::from(self.ui.window().scale_factor()));
                self.input.borrow_mut().window_pointer = (at.x, at.y);
            }
            WindowEvent::MouseWheel { delta, .. } => self.input.borrow_mut().notched = matches!(delta, MouseScrollDelta::LineDelta(..)),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => return self.key(event),
            WindowEvent::Ime(event) if self.page_has_keyboard() => return self.compose(event),
            _ => {}
        }
        EventResult::Propagate
    }

    fn page_has_keyboard(&self) -> bool {
        self.ui.get_page_focused() && !self.modal()
    }

    fn key(&self, event: &KeyEvent) -> EventResult {
        let pressed = event.state == ElementState::Pressed;
        let modifiers = self.input.borrow().modifiers;
        if self.modal() {
            return EventResult::Propagate;
        }
        if pressed {
            if event.logical_key == Key::Named(NamedKey::Escape) && self.escape() {
                return EventResult::PreventDefault;
            }
            if let Some(command) = shortcut(event, modifiers) {
                // Holding Ctrl+W or Ctrl+T must not close or open dozens of tabs.
                if !event.repeat || command.starts_with("zoom") || command.ends_with("tab") && !["new-tab", "close-tab"].contains(&command) {
                    on_ui_thread(move |app| app.command(command));
                }
                return EventResult::PreventDefault;
            }
        }
        if !self.page_has_keyboard() {
            return EventResult::Propagate;
        }
        let Some(view) = self.keyboard_view() else { return EventResult::Propagate };
        if pressed && !event.repeat {
            let paste = modifiers.control_key() && input::virtual_key(event.physical_key, &event.logical_key) == i32::from(b'V')
                || modifiers.shift_key() && event.logical_key == Key::Named(NamedKey::Insert);
            if paste {
                clipboard::before_paste();
            }
            self.shell().set_tooltip("".into());
        }
        input::send_key(&view, event, self.flags());
        // Slint keeps its own idea of which modifiers are down.
        if is_modifier(&event.logical_key) { EventResult::Propagate } else { EventResult::PreventDefault }
    }

    /// Esc closes the topmost thing; false if there is nothing and the page should get it.
    fn escape(&self) -> bool {
        let shell = self.shell();
        if shell.get_popover() != Popover::None && shell.get_popover() != Popover::Suggestions {
            on_ui_thread(App::close_popover);
            return true;
        }
        if !self.ui.get_page_focused() {
            return false;
        }
        if shell.get_find_open() {
            on_ui_thread(App::close_find);
            return true;
        }
        if self.strip.borrow().active_tab().is_some_and(|t| t.fullscreen) {
            if let Some(view) = self.active_view() {
                view.with_host(|_, host| host.exit_fullscreen(1));
            }
            return true;
        }
        if self.strip.borrow().active_tab().is_some_and(|t| t.loading)
            && let Some(view) = self.active_view()
        {
            view.with_host(|browser, _| browser.stop_load());
        }
        false
    }

    fn compose(&self, event: &Ime) -> EventResult {
        let Some(view) = self.keyboard_view() else { return EventResult::Propagate };
        match event {
            Ime::Preedit(text, cursor) => input::compose(&view, text, cursor.map(|(start, _)| start)),
            Ime::Commit(text) => input::commit(&view, text),
            Ime::Enabled | Ime::Disabled => {}
        }
        EventResult::PreventDefault
    }

    /// The page (not a Prism text field) now has or lost the keyboard.
    pub(super) fn page_focus_changed(&self) {
        if self.ui.get_page_focused() {
            self.ui.window().with_winit_window(|w| w.set_ime_allowed(true));
        }
        self.give_focus();
    }

    pub(super) fn place_input_method(&self, x: i32, y: i32, width: i32, height: i32) {
        let (left, top) = self.page_origin();
        self.ui.window().with_winit_window(|w| {
            w.set_ime_cursor_area(
                winit::dpi::LogicalPosition::new(f64::from(left) + f64::from(x), f64::from(top) + f64::from(y)),
                winit::dpi::LogicalSize::new(f64::from(width.max(1)), f64::from(height.max(1))),
            );
        });
    }

    /// Where the active page starts, in window coordinates.
    pub(super) fn page_origin(&self) -> (f32, f32) {
        let (mut x, mut y) = (self.ui.get_page_x(), self.ui.get_page_y());
        let shell = self.shell();
        if self.strip.borrow().panes().len() > 1 && !shell.get_fullscreen() {
            y += 36.0;
            if shell.get_focused_pane() == 1 {
                x += self.sizes.get()[0].0 + 8.0;
            }
        }
        (x, y)
    }

    fn pointer(&self, surface: usize, kind: PointerEventKind, button: PointerEventButton, x: f32, y: f32) {
        let Some(view) = self.view_at(surface) else { return };
        let (px, py) = (x.round() as i32, y.round() as i32);
        self.input.borrow_mut().pointer = (x, y);
        if kind == PointerEventKind::Move {
            input::mouse_move(&view, px, py, self.flags(), false);
            return;
        }
        let button = match button {
            PointerEventButton::Left => Button::Left,
            PointerEventButton::Middle => Button::Middle,
            PointerEventButton::Right => Button::Right,
            PointerEventButton::Back | PointerEventButton::Forward => {
                if kind == PointerEventKind::Up {
                    let command = if button == PointerEventButton::Back { "back" } else { "forward" };
                    on_ui_thread(move |app| app.pane_command(surface as i32, command));
                }
                return;
            }
            _ => return,
        };
        if kind == PointerEventKind::Down {
            self.page_pressed(surface);
            let clicks = {
                let mut input = self.input.borrow_mut();
                let clicks = match input.last_click {
                    Some((at, lx, ly, b, n)) if b == button && at.elapsed() < DOUBLE_CLICK && (lx - x).abs() < 5.0 && (ly - y).abs() < 5.0 => {
                        n % 3 + 1
                    }
                    _ => 1,
                };
                input.last_click = Some((Instant::now(), x, y, button, clicks));
                input.buttons |= button.flag();
                clicks
            };
            input::mouse_button(&view, px, py, self.flags(), button, false, clicks);
        } else {
            // Cancel (the window lost the pointer) ends a press like a release does.
            let flags = self.flags();
            self.input.borrow_mut().buttons &= !button.flag();
            let clicks = self.input.borrow().last_click.map_or(1, |c| c.4);
            input::mouse_button(&view, px, py, flags, button, true, clicks);
        }
    }

    /// A press on a page: it gets the keyboard, and popovers that only float over it close.
    pub(super) fn page_pressed(&self, surface: usize) {
        self.shell().set_tooltip("".into());
        if surface < 2 {
            if [Popover::Suggestions, Popover::Logins].contains(&self.shell().get_popover()) {
                self.shell().set_popover(Popover::None);
            }
            let pane = self.strip.borrow().panes().get(surface).copied();
            if let Some(id) = pane.filter(|id| *id != self.strip.borrow().active) {
                on_ui_thread(move |app| app.select(id));
            }
        }
        if !self.ui.get_page_focused() {
            self.ui.invoke_focus_page();
        }
    }

    fn pointer_left(&self, surface: usize) {
        if let Some(view) = self.view_at(surface) {
            let (x, y) = self.input.borrow().pointer;
            input::mouse_move(&view, x as i32, y as i32, self.flags(), true);
        }
        self.shell().set_tooltip("".into());
        self.shell().set_status("".into());
    }

    fn scroll(&self, surface: usize, dx: f32, dy: f32, x: f32, y: f32) {
        let flags = self.flags();
        if flags & CONTROL != 0 {
            if dy != 0.0 {
                let step = if dy > 0.0 { "zoom-in" } else { "zoom-out" };
                on_ui_thread(move |app| app.command(step));
            }
            return;
        }
        let Some(view) = self.view_at(surface) else { return };
        // A notch is 60 px for Slint and 120 for Chromium; touchpads send exact pixels.
        let factor = if self.input.borrow().notched { 2.0 } else { 1.0 };
        let (mut dx, mut dy) = (dx * factor, dy * factor);
        if flags & SHIFT != 0 && dx == 0.0 {
            (dx, dy) = (dy, 0.0);
        }
        self.shell().set_tooltip("".into());
        input::wheel(&view, x.round() as i32, y.round() as i32, flags & !SHIFT, dx.round() as i32, dy.round() as i32);
    }
}
