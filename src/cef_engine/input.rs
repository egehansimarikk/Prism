//! Window input → Chromium input events.
//!
//! Keys come straight from winit (not through Slint's key events) because
//! pages need physical key codes, repeats and key-up events.

use std::sync::atomic::Ordering;

use cef::sys::cef_drag_operations_mask_t as Operation;
use cef::*;
use slint::winit_030::winit;
use winit::event::{ElementState, KeyEvent as WinitKey};
use winit::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::platform::scancode::PhysicalKeyExtScancode;

use super::view::{View, lock};

pub const SHIFT: u32 = 1 << 1;
pub const CONTROL: u32 = 1 << 2;
pub const ALT: u32 = 1 << 3;
pub const LEFT_BUTTON: u32 = 1 << 4;
pub const MIDDLE_BUTTON: u32 = 1 << 5;
pub const RIGHT_BUTTON: u32 = 1 << 6;
const COMMAND: u32 = 1 << 7;
const KEYPAD: u32 = 1 << 9;
const REPEAT: u32 = 1 << 13;

pub fn modifier_flags(state: ModifiersState) -> u32 {
    let flag = |on: bool, bit: u32| if on { bit } else { 0 };
    flag(state.shift_key(), SHIFT) | flag(state.control_key(), CONTROL) | flag(state.alt_key(), ALT) | flag(state.super_key(), COMMAND)
}

/// Windows virtual-key code of a key, as DOM `keyCode` expects it.
pub fn virtual_key(physical: PhysicalKey, logical: &Key) -> i32 {
    // Letters and digits follow the layout (Ctrl+Z is where the user's Z is).
    if let Key::Character(text) = logical
        && let Some(c) = text.chars().next()
        && c.is_ascii_alphanumeric()
    {
        return c.to_ascii_uppercase() as i32;
    }
    let PhysicalKey::Code(code) = physical else { return 0 };
    use KeyCode::*;
    match code {
        Backspace => 0x08,
        Tab => 0x09,
        Enter | NumpadEnter => 0x0D,
        ShiftLeft | ShiftRight => 0x10,
        ControlLeft | ControlRight => 0x11,
        AltLeft | AltRight => 0x12,
        Pause => 0x13,
        CapsLock => 0x14,
        Escape => 0x1B,
        Space => 0x20,
        PageUp => 0x21,
        PageDown => 0x22,
        End => 0x23,
        Home => 0x24,
        ArrowLeft => 0x25,
        ArrowUp => 0x26,
        ArrowRight => 0x27,
        ArrowDown => 0x28,
        PrintScreen => 0x2C,
        Insert => 0x2D,
        Delete => 0x2E,
        Digit0 => 0x30,
        Digit1 => 0x31,
        Digit2 => 0x32,
        Digit3 => 0x33,
        Digit4 => 0x34,
        Digit5 => 0x35,
        Digit6 => 0x36,
        Digit7 => 0x37,
        Digit8 => 0x38,
        Digit9 => 0x39,
        KeyA => 0x41,
        KeyB => 0x42,
        KeyC => 0x43,
        KeyD => 0x44,
        KeyE => 0x45,
        KeyF => 0x46,
        KeyG => 0x47,
        KeyH => 0x48,
        KeyI => 0x49,
        KeyJ => 0x4A,
        KeyK => 0x4B,
        KeyL => 0x4C,
        KeyM => 0x4D,
        KeyN => 0x4E,
        KeyO => 0x4F,
        KeyP => 0x50,
        KeyQ => 0x51,
        KeyR => 0x52,
        KeyS => 0x53,
        KeyT => 0x54,
        KeyU => 0x55,
        KeyV => 0x56,
        KeyW => 0x57,
        KeyX => 0x58,
        KeyY => 0x59,
        KeyZ => 0x5A,
        SuperLeft => 0x5B,
        SuperRight => 0x5C,
        ContextMenu => 0x5D,
        Numpad0 => 0x60,
        Numpad1 => 0x61,
        Numpad2 => 0x62,
        Numpad3 => 0x63,
        Numpad4 => 0x64,
        Numpad5 => 0x65,
        Numpad6 => 0x66,
        Numpad7 => 0x67,
        Numpad8 => 0x68,
        Numpad9 => 0x69,
        NumpadMultiply => 0x6A,
        NumpadAdd => 0x6B,
        NumpadSubtract => 0x6D,
        NumpadDecimal => 0x6E,
        NumpadDivide => 0x6F,
        F1 => 0x70,
        F2 => 0x71,
        F3 => 0x72,
        F4 => 0x73,
        F5 => 0x74,
        F6 => 0x75,
        F7 => 0x76,
        F8 => 0x77,
        F9 => 0x78,
        F10 => 0x79,
        F11 => 0x7A,
        F12 => 0x7B,
        NumLock => 0x90,
        ScrollLock => 0x91,
        Semicolon => 0xBA,
        Equal => 0xBB,
        Comma => 0xBC,
        Minus => 0xBD,
        Period => 0xBE,
        Slash => 0xBF,
        Backquote => 0xC0,
        BracketLeft => 0xDB,
        Backslash => 0xDC,
        BracketRight => 0xDD,
        Quote => 0xDE,
        IntlBackslash => 0xE2,
        _ => 0,
    }
}

/// What a key types, if anything. Shortcuts (Ctrl, Super) type nothing;
/// AltGr arrives as plain text.
fn typed(event: &WinitKey, flags: u32) -> Option<String> {
    let command = flags & (CONTROL | COMMAND) != 0;
    match &event.logical_key {
        Key::Named(NamedKey::Enter) => Some("\r".into()),
        _ if command => None,
        _ => event.text_with_all_modifiers().map(String::from).filter(|t| !t.is_empty()),
    }
}

pub fn send_key(view: &View, event: &WinitKey, flags: u32) {
    let vk = virtual_key(event.physical_key, &event.logical_key);
    // X11 key codes are evdev codes + 8; Chromium derives DOM `code` from them.
    let native = event.physical_key.to_scancode().map_or(0, |c| c as i32 + 8);
    let mut modifiers = flags;
    if event.repeat {
        modifiers |= REPEAT;
    }
    if event.location == KeyLocation::Numpad {
        modifiers |= KEYPAD;
    }
    let text = typed(event, flags);
    let pressed = event.state == ElementState::Pressed;
    let unit = text.as_deref().and_then(|t| t.encode_utf16().next()).unwrap_or(0);
    view.with_host(move |_, host| {
        let base = KeyEvent {
            modifiers,
            windows_key_code: vk,
            native_key_code: native,
            is_system_key: i32::from(modifiers & ALT != 0),
            character: unit,
            unmodified_character: unit,
            ..Default::default()
        };
        if !pressed {
            host.send_key_event(Some(&KeyEvent { type_: KeyEventType::KEYUP, ..base }));
            return;
        }
        host.send_key_event(Some(&KeyEvent { type_: KeyEventType::RAWKEYDOWN, ..base.clone() }));
        let Some(text) = text else { return };
        if text.encode_utf16().count() == 1 {
            host.send_key_event(Some(&KeyEvent { type_: KeyEventType::CHAR, windows_key_code: i32::from(unit), ..base }));
        } else {
            host.ime_commit_text(Some(&text.as_str().into()), None, 0);
        }
    });
}

const NO_RANGE: Range = Range { from: u32::MAX, to: u32::MAX };

/// The input method is composing `text`; `cursor` is a byte offset into it.
pub fn compose(view: &View, text: &str, cursor: Option<usize>) {
    let units = text.encode_utf16().count() as u32;
    let caret = cursor.and_then(|c| text.get(..c)).map_or(units, |t| t.encode_utf16().count() as u32);
    let text = text.to_string();
    view.with_host(move |_, host| {
        if text.is_empty() {
            host.ime_cancel_composition();
            return;
        }
        let underline = CompositionUnderline { range: Range { from: 0, to: units }, color: 0xff00_0000, ..Default::default() };
        host.ime_set_composition(
            Some(&text.as_str().into()),
            Some(&[underline]),
            Some(&NO_RANGE),
            Some(&Range { from: caret, to: caret }),
        );
    });
}

pub fn commit(view: &View, text: &str) {
    let text = text.to_string();
    view.with_host(move |_, host| host.ime_commit_text(Some(&text.as_str().into()), Some(&NO_RANGE), 0));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Button {
    pub fn flag(self) -> u32 {
        match self {
            Button::Left => LEFT_BUTTON,
            Button::Middle => MIDDLE_BUTTON,
            Button::Right => RIGHT_BUTTON,
        }
    }
}

/// End the drag Prism plays through inside the page (see `Render::start_dragging`).
/// Without this Chromium stays in its drag and Prism keeps sending drag positions
/// instead of mouse moves, so no text can be selected any more.
fn end_drag(view: &View, host: &BrowserHost, event: &MouseEvent, dropped: bool) {
    let accepted = view.drag_accepted.swap(false, Ordering::AcqRel);
    if dropped {
        host.drag_target_drop(Some(event));
    } else {
        host.drag_target_drag_leave();
    }
    // What the page agreed to: a drag nobody wanted must not look like a move,
    // or the dragged text would be taken out of its source.
    let operation = if dropped && accepted { Operation::DRAG_OPERATION_MOVE } else { Operation::DRAG_OPERATION_NONE };
    host.drag_source_ended_at(event.x, event.y, operation.into());
    host.drag_source_system_drag_ended();
}

/// The drag has to end even when its button release never came (or came before the drag began).
fn drag_is_stale(flags: u32) -> bool {
    flags & LEFT_BUTTON == 0
}

pub fn mouse_move(view: &View, x: i32, y: i32, flags: u32, leave: bool) {
    let view_ = view.clone();
    view.with_host(move |_, host| {
        let event = MouseEvent { x, y, modifiers: flags };
        if lock(&view_.dragging).is_some() {
            if !drag_is_stale(flags) {
                host.drag_target_drag_over(Some(&event), Operation::DRAG_OPERATION_EVERY.into());
                return;
            }
            lock(&view_.dragging).take();
            end_drag(&view_, host, &event, false);
        }
        host.send_mouse_move_event(Some(&event), i32::from(leave));
    });
}

pub fn mouse_button(view: &View, x: i32, y: i32, flags: u32, button: Button, up: bool, clicks: i32) {
    let view_ = view.clone();
    view.with_host(move |_, host| {
        let event = MouseEvent { x, y, modifiers: flags };
        if button == Button::Left {
            view_.left_down.store(!up, Ordering::Release);
        }
        if up && lock(&view_.dragging).take().is_some() {
            end_drag(&view_, host, &event, true);
        }
        let kind = match button {
            Button::Left => MouseButtonType::LEFT,
            Button::Middle => MouseButtonType::MIDDLE,
            Button::Right => MouseButtonType::RIGHT,
        };
        host.send_mouse_click_event(Some(&event), kind, i32::from(up), clicks);
    });
}

pub fn wheel(view: &View, x: i32, y: i32, flags: u32, dx: i32, dy: i32) {
    view.with_host(move |_, host| host.send_mouse_wheel_event(Some(&MouseEvent { x, y, modifiers: flags }), dx, dy));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_follow_the_layout_and_the_rest_the_position() {
        let code = |c| PhysicalKey::Code(c);
        // QWERTZ: the key at the QWERTY "Y" position types "z".
        assert_eq!(virtual_key(code(KeyCode::KeyY), &Key::Character("z".into())), 'Z' as i32);
        assert_eq!(virtual_key(code(KeyCode::KeyI), &Key::Character("ı".into())), 0x49);
        assert_eq!(virtual_key(code(KeyCode::ArrowLeft), &Key::Named(NamedKey::ArrowLeft)), 0x25);
        assert_eq!(virtual_key(code(KeyCode::F12), &Key::Named(NamedKey::F12)), 0x7B);
    }

    #[test]
    fn modifiers_map_to_cef_flags() {
        assert_eq!(modifier_flags(ModifiersState::CONTROL | ModifiersState::SHIFT), CONTROL | SHIFT);
        assert_eq!(modifier_flags(ModifiersState::empty()), 0);
    }
}
