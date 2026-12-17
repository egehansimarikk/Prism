//! Prism's addition: files dragged onto the client's surfaces are reported to a
//! handler.
//!
//! This has to live in the clipboard: KWin sends a drag to only one of a
//! client's data devices, and the clipboard's is the first one there is.
//! Set `PRISM_DND_DEBUG=1` to trace what the compositor says.

use std::io::{ErrorKind, Read};
use std::os::unix::io::AsRawFd;
use std::sync::{Arc, Mutex, OnceLock};

use sctk::data_device_manager::data_device::DataDeviceData;
use sctk::data_device_manager::data_offer::DragOffer;
use sctk::reexports::calloop::{PostAction, RegistrationToken};
use sctk::reexports::client::Proxy;
use sctk::reexports::client::protocol::wl_data_device::WlDataDevice;
use sctk::reexports::client::protocol::wl_data_device_manager::DndAction;
use sctk::reexports::client::protocol::wl_surface::WlSurface;

use crate::state::{State, set_non_blocking};

const URI_LIST: &str = "text/uri-list";
/// More than any real list of files.
const LIST_LIMIT: usize = 1 << 20;

/// What a drag of files does. `surface` is the `wl_surface` proxy's address,
/// positions are surface-local, `uri_list` is the raw `text/uri-list`.
#[derive(Debug, Clone)]
pub enum Drag {
    Over { surface: usize, x: f64, y: f64, uri_list: Arc<str> },
    Leave { surface: usize },
    Drop { surface: usize, x: f64, y: f64, uri_list: Arc<str> },
}

type Handler = Arc<dyn Fn(Drag) + Send + Sync>;

static HANDLER: Mutex<Option<Handler>> = Mutex::new(None);

/// Report drags to `handler`, called on the clipboard's thread.
pub fn set_handler(handler: impl Fn(Drag) + Send + Sync + 'static) {
    *HANDLER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(handler));
}

/// Whether `PRISM_DND_DEBUG=1` is set.
pub fn debug() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| std::env::var_os("PRISM_DND_DEBUG").is_some_and(|v| v == "1"))
}

macro_rules! trace {
    ($($arg:tt)*) => {
        if crate::dnd::debug() {
            eprintln!("prism-dnd: {}", format_args!($($arg)*));
        }
    };
}
pub(crate) use trace;

fn report(drag: Drag) {
    let handler = HANDLER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match handler {
        Some(handler) => handler(drag),
        None => trace!("no handler is registered yet; the drag is ignored"),
    }
}

/// The drag of files that is over one of our surfaces, or was just dropped.
pub(crate) struct Active {
    device: WlDataDevice,
    offer: DragOffer,
    surface: usize,
    x: f64,
    y: f64,
    /// `None` until the source has written the whole list.
    uri_list: Option<Arc<str>>,
    dropped: bool,
    reading: Option<RegistrationToken>,
}

fn current_offer(device: &WlDataDevice) -> Option<DragOffer> {
    device.data::<DataDeviceData>().and_then(DataDeviceData::drag_offer)
}

/// Say that the files are wanted, as a copy: a source must never think it may
/// delete them. Version 3 needs both before the compositor allows a drop.
fn accept(offer: &DragOffer) {
    offer.accept_mime_type(offer.serial, Some(URI_LIST.into()));
    offer.set_actions(DndAction::Copy, DndAction::Copy);
}

impl State {
    pub(crate) fn drag_enter(&mut self, device: &WlDataDevice, x: f64, y: f64, surface: &WlSurface) {
        self.drag_forget();
        let Some(offer) = current_offer(device) else {
            trace!("enter at {x:.0},{y:.0} without an offer");
            return;
        };
        let mimes = offer.with_mime_types(<[String]>::to_vec);
        let surface = surface.id().as_ptr() as usize;
        trace!(
            "enter serial={} surface={surface:#x} at {x:.0},{y:.0} version={} source_actions={:?} mimes={mimes:?}",
            offer.serial,
            offer.inner().version(),
            offer.source_actions,
        );
        if !mimes.iter().any(|m| m == URI_LIST) {
            offer.accept_mime_type(offer.serial, None);
            return;
        }
        accept(&offer);
        trace!("accept({}, {URI_LIST}) set_actions(Copy, Copy)", offer.serial);
        let reading = self.drag_read(&offer);
        self.drag =
            Some(Active { device: device.clone(), offer, surface, x, y, uri_list: None, dropped: false, reading });
    }

    /// Ask for the list and read it as it comes, without holding up this
    /// thread: the source may need it to carry on.
    fn drag_read(&mut self, offer: &DragOffer) -> Option<RegistrationToken> {
        let pipe = match offer.receive(URI_LIST.into()) {
            Ok(pipe) => pipe,
            Err(err) => {
                trace!("receive failed: {err}");
                return None;
            },
        };
        if let Err(err) = set_non_blocking(pipe.as_raw_fd()) {
            trace!("receive failed: {err}");
            return None;
        }
        trace!("receive({URI_LIST})");
        let mut chunk = [0; 4096];
        let mut content = Vec::new();
        self.loop_handle
            .insert_source(pipe, move |_, file, state| {
                // SAFETY: the file is not replaced or closed here.
                let file = unsafe { file.get_mut() };
                loop {
                    match file.read(&mut chunk) {
                        Ok(0) => {
                            state.drag_list(Some(String::from_utf8_lossy(&content).into()));
                            break PostAction::Remove;
                        },
                        Ok(n) if content.len() + n <= LIST_LIMIT => content.extend_from_slice(&chunk[..n]),
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break PostAction::Continue,
                        Err(err) if err.kind() == ErrorKind::Interrupted => {},
                        _ => {
                            state.drag_list(None);
                            break PostAction::Remove;
                        },
                    }
                }
            })
            .map_err(|err| trace!("cannot watch the pipe: {}", err.error))
            .ok()
    }

    /// The source has written the list (`None`: reading it failed).
    fn drag_list(&mut self, list: Option<Arc<str>>) {
        let Some(drag) = &mut self.drag else { return };
        drag.reading = None;
        trace!("uri-list: {list:?}");
        let Some(list) = list else {
            self.drag_abandon();
            return;
        };
        drag.uri_list = Some(list.clone());
        if drag.dropped {
            self.drag_complete();
        } else {
            report(Drag::Over { surface: drag.surface, x: drag.x, y: drag.y, uri_list: list });
        }
    }

    pub(crate) fn drag_motion(&mut self, x: f64, y: f64) {
        let Some(drag) = &mut self.drag else { return };
        (drag.x, drag.y) = (x, y);
        accept(&drag.offer);
        let action = current_offer(&drag.device).map(|o| o.selected_action);
        trace!("motion {x:.0},{y:.0} action={action:?}");
        if let Some(list) = &drag.uri_list {
            report(Drag::Over { surface: drag.surface, x, y, uri_list: list.clone() });
        }
    }

    pub(crate) fn drag_leave(&mut self) {
        // After a drop, leave is only the end of the pointer's visit.
        if self.drag.as_ref().is_some_and(|d| !d.dropped) {
            trace!("leave");
            self.drag_abandon();
        }
    }

    pub(crate) fn drag_drop(&mut self) {
        let Some(drag) = &mut self.drag else {
            trace!("drop of something other than files");
            return;
        };
        drag.dropped = true;
        trace!("drop at {:.0},{:.0}", drag.x, drag.y);
        if drag.uri_list.is_some() {
            self.drag_complete();
        }
    }

    /// Dropped and read: report it and tell the source we are done.
    fn drag_complete(&mut self) {
        let Some(drag) = self.drag.take() else { return };
        let Some(list) = drag.uri_list else { return };
        // The action may have been settled after `enter`.
        let action = current_offer(&drag.device).filter(|o| *o == drag.offer).map(|o| o.selected_action);
        report(Drag::Drop { surface: drag.surface, x: drag.x, y: drag.y, uri_list: list });
        // Without an agreed action, `finish` would be a protocol error.
        if action.is_some_and(|a| !a.is_empty()) {
            drag.offer.finish();
            trace!("finish (action={action:?})");
        } else {
            trace!("no action was agreed ({action:?}); not finishing");
        }
        drag.offer.destroy();
    }

    /// Give up on the drag, telling Prism if it was on a surface.
    fn drag_abandon(&mut self) {
        let Some(drag) = &self.drag else { return };
        let (surface, dropped, offer) = (drag.surface, drag.dropped, drag.offer.clone());
        self.drag_forget();
        report(Drag::Leave { surface });
        // An offer that was dropped is ours to destroy; the toolkit handles the rest.
        if dropped {
            offer.destroy();
        }
    }

    fn drag_forget(&mut self) {
        if let Some(token) = self.drag.take().and_then(|d| d.reading) {
            self.loop_handle.remove(token);
        }
    }
}
