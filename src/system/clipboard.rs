//! Keeps the clipboards of Wayland and of Chromium's X11 side in step.
//!
//! Chromium can only share its frames as GPU buffers when it runs on X11, so
//! it reads and writes the X11 clipboard. The compositor only copies between
//! the two while an X11 window has the focus, and Prism's window is a Wayland
//! one. This bridge does it instead: [`before_paste`] hands the Wayland
//! clipboard to X11, and a watcher copies whatever a page puts on the X11
//! clipboard back to Wayland. In a pure X11 session there is nothing to do.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wl_clipboard_rs::{copy, paste};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
    SelectionRequestEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use zeroize::Zeroizing;

/// Formats worth carrying over, best first.
const TYPES: [&str; 6] = ["text/html", "image/png", "text/uri-list", "text/plain;charset=utf-8", "chromium/x-web-custom-data", SECRET_HINT];
/// Set to `secret`, it asks clipboard managers (Klipper, KeePassXC's convention) not to keep the text.
const SECRET_HINT: &str = "x-kde-passwordManagerHint";
const LIMIT: usize = 64 << 20;
const TEXT: &str = "text/plain;charset=utf-8";
/// The names clients ask the plain text by, best first.
const TEXT_NAMES: [&str; 5] = [TEXT, "text/plain", "UTF8_STRING", "STRING", "TEXT"];

type Contents = HashMap<String, Vec<u8>>;

struct Bridge {
    x: RustConnection,
    window: Window,
    atoms: Atoms,
    /// What Prism currently offers on the X11 clipboard.
    offered: Mutex<Arc<Contents>>,
}

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    utf8: Atom,
    property: Atom,
    incr: Atom,
    types: Vec<(String, Atom)>,
}

static BRIDGE: OnceLock<Arc<Bridge>> = OnceLock::new();

fn connect() -> Result<Bridge> {
    let (x, screen) = x11rb::connect(None)?;
    let root = x.setup().roots.get(screen).context("no X11 screen")?.root;
    let window = x.generate_id()?;
    let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
    x.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux)?;
    let atom = |name: &str| -> Result<Atom> { Ok(x.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let atoms = Atoms {
        clipboard: atom("CLIPBOARD")?,
        targets: atom("TARGETS")?,
        utf8: atom("UTF8_STRING")?,
        property: atom("PRISM_CLIPBOARD")?,
        incr: atom("INCR")?,
        types: TYPES.iter().map(|t| Ok((t.to_string(), atom(t)?))).collect::<Result<_>>()?,
    };
    x.xfixes_query_version(5, 0)?.reply()?;
    x.xfixes_select_selection_input(window, atoms.clipboard, SelectionEventMask::SET_SELECTION_OWNER)?;
    x.flush()?;
    Ok(Bridge { x, window, atoms, offered: Mutex::default() })
}

/// Start the bridge if this is a Wayland session with XWayland.
pub fn start() {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() || std::env::var_os("DISPLAY").is_none() {
        return;
    }
    let bridge = match connect() {
        Ok(bridge) => Arc::new(bridge),
        Err(err) => {
            eprintln!("prism: copy and paste between pages and other programs may not work: {err:#}");
            return;
        }
    };
    let _ = BRIDGE.set(bridge.clone());
    let spawned = std::thread::Builder::new().name("prism-clipboard".into()).spawn(move || {
        if let Err(err) = bridge.run() {
            eprintln!("prism: the clipboard bridge stopped: {err:#}");
        }
    });
    if let Err(err) = spawned {
        eprintln!("prism: the clipboard bridge did not start: {err}");
    }
}

/// Make the desktop's clipboard available to Chromium. Blocking (a few
/// milliseconds); call it right before a paste.
pub fn before_paste() {
    let Some(bridge) = BRIDGE.get() else { return };
    let contents = wayland_contents();
    if contents.is_empty() {
        return;
    }
    if let Ok(mut offered) = bridge.offered.lock() {
        *offered = Arc::new(contents);
    }
    let own = || -> Result<()> {
        bridge.x.set_selection_owner(bridge.window, bridge.atoms.clipboard, x11rb::CURRENT_TIME)?;
        bridge.x.sync()?;
        Ok(())
    };
    if let Err(err) = own() {
        eprintln!("prism: the clipboard could not be handed to the page: {err:#}");
    }
}

fn wayland_contents() -> Contents {
    let mut out = Contents::new();
    let (clipboard, seat) = (paste::ClipboardType::Regular, paste::Seat::Unspecified);
    let Ok(types) = paste::get_mime_types(clipboard, seat) else { return out };
    for kind in TYPES {
        let wanted = match kind {
            // Never `MimeType::Text`: without a plain-text type it takes any `text/*`, HTML included.
            TEXT => match TEXT_NAMES.iter().find(|name| types.contains(**name)) {
                Some(name) => paste::MimeType::Specific(name),
                None => continue,
            },
            _ if types.contains(kind) => paste::MimeType::Specific(kind),
            _ => continue,
        };
        if let Ok((pipe, _)) = paste::get_contents(clipboard, seat, wanted) {
            let mut data = Vec::new();
            if pipe.take(LIMIT as u64).read_to_end(&mut data).is_ok() && !data.is_empty() {
                out.insert(kind.to_string(), data);
            }
        }
    }
    out
}

/// Put plain text on the desktop's clipboard and the one pages see.
pub fn copy_text(text: &str) {
    offer(Contents::from([(TEXT.to_string(), text.as_bytes().to_vec())]));
}

pub fn copy_png(png: Vec<u8>) {
    offer(Contents::from([("image/png".to_string(), png)]));
}

fn offer(contents: Contents) {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        give_to_wayland(&contents);
    } else {
        // An X11 session: own the selection ourselves.
        let bridge = match BRIDGE.get() {
            Some(bridge) => bridge.clone(),
            None => match connect() {
                Ok(bridge) => {
                    let bridge = Arc::new(bridge);
                    let _ = BRIDGE.set(bridge.clone());
                    let server = bridge.clone();
                    std::thread::spawn(move || server.run());
                    bridge
                }
                Err(err) => {
                    eprintln!("prism: nothing was copied: {err:#}");
                    return;
                }
            },
        };
        if let Ok(mut offered) = bridge.offered.lock() {
            *offered = Arc::new(contents);
        }
        let _ = bridge.x.set_selection_owner(bridge.window, bridge.atoms.clipboard, x11rb::CURRENT_TIME);
        let _ = bridge.x.flush();
    }
}

/// How long a copied password stays on the clipboard.
pub const SECRET_TIME: Duration = Duration::from_secs(45);

/// The password on the clipboard, and which copy it was.
static SECRET: Mutex<Option<(u64, Zeroizing<String>)>> = Mutex::new(None);

/// Copy a password, and take it off the clipboard again after [`SECRET_TIME`]
/// or when Prism closes, unless something else was copied since. Best effort: a
/// clipboard manager that ignores [`SECRET_HINT`] may keep it.
pub fn copy_secret(secret: &str) {
    static COPIES: AtomicU64 = AtomicU64::new(0);
    let copy = COPIES.fetch_add(1, Ordering::Relaxed);
    *lock_secret() = Some((copy, Zeroizing::new(secret.to_string())));
    offer(secret_contents(secret));
    crate::services::get().runtime.spawn(async move {
        tokio::time::sleep(SECRET_TIME).await;
        // A newer copy has its own timer.
        let _ = tokio::task::spawn_blocking(move || clear_secret(Some(copy))).await;
    });
}

fn lock_secret() -> std::sync::MutexGuard<'static, Option<(u64, Zeroizing<String>)>> {
    SECRET.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clear the clipboard if it still holds the copied password. With `copy`, only
/// if that is still the latest one. Blocking; also called when Prism closes.
pub fn clear_secret(copy: Option<u64>) {
    let secret = lock_secret().take_if(|(latest, _)| copy.is_none_or(|c| c == *latest));
    let Some((_, secret)) = secret else { return };
    if let Ok(mut given) = GIVEN.lock()
        && given.as_ref().is_some_and(|(_, contents)| still_holds(contents, &secret))
    {
        *given = None;
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && still_holds(&wayland_contents(), &secret)
        && let Err(err) = copy::clear(copy::ClipboardType::Regular, copy::Seat::All)
    {
        eprintln!("prism: the copied password is still on the clipboard: {err}");
    }
    // The X11 side: all of an X11 session, or what was handed over for a paste.
    if let Some(bridge) = BRIDGE.get()
        && let Err(err) = bridge.withdraw(&secret)
    {
        eprintln!("prism: the copied password is still on the X11 clipboard: {err:#}");
    }
}

/// Whether the clipboard still holds what was copied as a secret.
fn still_holds(contents: &Contents, secret: &str) -> bool {
    contents.get(TEXT).is_some_and(|text| text == secret.as_bytes())
}

fn secret_contents(secret: &str) -> Contents {
    Contents::from([(TEXT.to_string(), secret.as_bytes().to_vec()), (SECRET_HINT.to_string(), b"secret".to_vec())])
}

/// What was last handed to Wayland. The compositor may copy it back to X11.
static GIVEN: Mutex<Option<(Instant, Contents)>> = Mutex::new(None);

fn just_given(contents: &Contents) -> bool {
    GIVEN.lock().is_ok_and(|g| g.as_ref().is_some_and(|(at, given)| at.elapsed() < Duration::from_secs(2) && given == contents))
}

/// What goes on the Wayland clipboard, in the order it is advertised: the plain text
/// under every name clients use for it, then the rest.
///
/// wl-clipboard-rs would otherwise fill the plain-text names from the *first text-like
/// source*. Contents come from a `HashMap`, so now and then that was the HTML, and a
/// terminal pasting `text/plain;charset=utf-8` got `<span class="hljs-string">…`.
fn wayland_offer(contents: &Contents) -> Vec<(&str, &[u8])> {
    let mut offer: Vec<(&str, &[u8])> = Vec::new();
    if let Some(text) = contents.get(TEXT) {
        offer.extend(TEXT_NAMES.iter().map(|name| (*name, text.as_slice())));
    }
    offer.extend(TYPES.iter().filter(|kind| **kind != TEXT).filter_map(|kind| Some((*kind, contents.get(*kind)?.as_slice()))));
    offer
}

fn give_to_wayland(contents: &Contents) {
    if let Ok(mut given) = GIVEN.lock() {
        *given = Some((Instant::now(), contents.clone()));
    }
    let sources: Vec<copy::MimeSource> = wayland_offer(contents)
        .into_iter()
        .map(|(kind, data)| copy::MimeSource {
            source: copy::Source::Bytes(data.into()),
            mime_type: copy::MimeType::Specific(kind.to_string()),
        })
        .collect();
    if sources.is_empty() {
        return;
    }
    let mut options = copy::Options::new();
    options.omit_additional_text_mime_types(true);
    if let Err(err) = options.copy_multi(sources) {
        eprintln!("prism: the copied text did not reach other programs: {err}");
    }
}

impl Bridge {
    /// Stop offering `secret`, if that is what is offered.
    fn withdraw(&self, secret: &str) -> Result<()> {
        if let Ok(mut offered) = self.offered.lock() {
            if !still_holds(&offered, secret) {
                return Ok(());
            }
            *offered = Arc::default();
        }
        // Another program may own the clipboard by now; then it is not ours to clear.
        if self.x.get_selection_owner(self.atoms.clipboard)?.reply()?.owner == self.window {
            self.x.set_selection_owner(x11rb::NONE, self.atoms.clipboard, x11rb::CURRENT_TIME)?;
            self.x.flush()?;
        }
        Ok(())
    }

    fn run(&self) -> Result<()> {
        loop {
            match self.x.wait_for_event()? {
                // A page copied something.
                Event::XfixesSelectionNotify(event) if event.owner != self.window && event.owner != x11rb::NONE => {
                    match self.read_x11() {
                        Ok(contents) if just_given(&contents) => {}
                        Ok(contents) => give_to_wayland(&contents),
                        Err(err) => eprintln!("prism: the copied text did not reach other programs: {err:#}"),
                    }
                }
                // Chromium pastes what we offer.
                Event::SelectionRequest(request) => self.serve(&request)?,
                _ => {}
            }
        }
    }

    fn read_x11(&self) -> Result<Contents> {
        let offered = self.request(self.atoms.targets)?.unwrap_or_default();
        let targets: Vec<Atom> = offered.as_chunks::<4>().0.iter().map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]])).collect();
        let mut out = Contents::new();
        for (kind, atom) in &self.atoms.types {
            let target = match kind.as_str() {
                TEXT if targets.contains(&self.atoms.utf8) => self.atoms.utf8,
                _ if targets.contains(atom) => *atom,
                _ => continue,
            };
            if let Some(data) = self.request(target)?.filter(|d| !d.is_empty()) {
                out.insert(kind.clone(), data);
            }
        }
        Ok(out)
    }

    /// Ask the owner of the selection for one format.
    fn request(&self, target: Atom) -> Result<Option<Vec<u8>>> {
        let (a, w) = (&self.atoms, self.window);
        self.x.convert_selection(w, a.clipboard, target, a.property, x11rb::CURRENT_TIME)?;
        self.x.flush()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let wait = |wanted: &dyn Fn(&Event) -> bool| -> Result<Option<Event>> {
            while Instant::now() < deadline {
                match self.x.poll_for_event()? {
                    Some(Event::SelectionRequest(request)) => self.serve(&request)?,
                    Some(event) if wanted(&event) => return Ok(Some(event)),
                    Some(_) => {}
                    None => std::thread::sleep(Duration::from_millis(2)),
                }
            }
            Ok(None)
        };
        let Some(Event::SelectionNotify(notify)) = wait(&|e| matches!(e, Event::SelectionNotify(_)))? else { return Ok(None) };
        if notify.property == x11rb::NONE {
            return Ok(None);
        }
        let take = || -> Result<_> { Ok(self.x.get_property(true, w, a.property, AtomEnum::ANY, 0, u32::MAX / 4)?.reply()?) };
        let first = take()?;
        if first.type_ != a.incr {
            return Ok(Some(first.value));
        }
        // Large data arrives in pieces; deleting the property asks for the next one.
        let mut data = Vec::new();
        loop {
            let new = |e: &Event| matches!(e, Event::PropertyNotify(p) if p.atom == a.property && p.state == x11rb::protocol::xproto::Property::NEW_VALUE);
            if wait(&new)?.is_none() {
                return Ok(None);
            }
            let piece = take()?.value;
            if piece.is_empty() {
                return Ok(Some(data));
            }
            data.extend(piece);
            if data.len() > LIMIT {
                return Ok(None);
            }
        }
    }

    fn serve(&self, request: &SelectionRequestEvent) -> Result<()> {
        let contents = self.offered.lock().map(|o| o.clone()).unwrap_or_default();
        let property = if request.property == x11rb::NONE { request.target } else { request.property };
        let data = |target: Atom| -> Option<&Vec<u8>> {
            if target == self.atoms.utf8 {
                return contents.get(TEXT);
            }
            self.atoms.types.iter().find(|(_, a)| *a == target).and_then(|(kind, _)| contents.get(kind))
        };
        let mut answered = false;
        if request.target == self.atoms.targets {
            let mut list = vec![self.atoms.targets];
            if contents.contains_key(TEXT) {
                list.push(self.atoms.utf8);
            }
            list.extend(self.atoms.types.iter().filter(|(kind, _)| contents.contains_key(kind)).map(|(_, a)| *a));
            self.x.change_property32(PropMode::REPLACE, request.requestor, property, AtomEnum::ATOM, &list)?;
            answered = true;
        } else if let Some(bytes) = data(request.target) {
            // One request holds at most the server's limit (16 MiB with BIG-REQUESTS).
            if bytes.len() + 64 < self.x.maximum_request_bytes() {
                self.x.change_property8(PropMode::REPLACE, request.requestor, property, request.target, bytes)?;
                answered = true;
            }
        }
        let reply = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if answered { property } else { x11rb::NONE },
        };
        self.x.send_event(false, request.requestor, EventMask::NO_EVENT, reply)?;
        self.x.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds<'a>(offer: &'a [(&'a str, &'a [u8])]) -> Vec<&'a str> {
        offer.iter().map(|(kind, _)| *kind).collect()
    }

    #[test]
    fn plain_text_is_offered_first_and_never_as_html() {
        // Many runs: the order of a HashMap changes from one to the next.
        for _ in 0..50 {
            let contents = Contents::from([
                ("text/html".to_string(), b"<span class=\"hljs-string\">a</span>".to_vec()),
                (TEXT.to_string(), b"a".to_vec()),
                ("text/uri-list".to_string(), b"file:///a".to_vec()),
                ("image/png".to_string(), vec![1, 2, 3]),
            ]);
            let offer = wayland_offer(&contents);
            assert_eq!(kinds(&offer), [TEXT, "text/plain", "UTF8_STRING", "STRING", "TEXT", "text/html", "image/png", "text/uri-list"]);
            for (kind, data) in &offer[..5] {
                assert_eq!(*data, b"a", "{kind} must hold the plain text");
            }
        }
    }

    #[test]
    fn a_secret_is_marked_for_clipboard_managers() {
        let contents = secret_contents("hunter2");
        let offer = wayland_offer(&contents);
        assert_eq!(kinds(&offer), [TEXT, "text/plain", "UTF8_STRING", "STRING", "TEXT", SECRET_HINT]);
        assert_eq!(offer.last().unwrap().1, b"secret");
        // Read back over X11 it is still recognised as Prism's own copy.
        assert!(TYPES.contains(&SECRET_HINT));
    }

    #[test]
    fn only_the_copied_secret_is_cleared() {
        assert!(still_holds(&secret_contents("hunter2"), "hunter2"));
        // Clipboard managers may drop the hint when they take over the text.
        assert!(still_holds(&Contents::from([(TEXT.to_string(), b"hunter2".to_vec())]), "hunter2"));
        assert!(!still_holds(&Contents::from([(TEXT.to_string(), b"something else".to_vec())]), "hunter2"));
        assert!(!still_holds(&Contents::from([("image/png".to_string(), vec![1])]), "hunter2"));
        assert!(!still_holds(&Contents::new(), "hunter2"));
    }

    #[test]
    fn nothing_is_made_up_for_a_copy_without_text() {
        let contents = Contents::from([("image/png".to_string(), vec![1])]);
        assert_eq!(kinds(&wayland_offer(&contents)), ["image/png"]);
        assert!(wayland_offer(&Contents::new()).is_empty());
    }
}
