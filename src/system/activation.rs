//! Bring a window to the front on Wayland with a token from elsewhere (`xdg_activation_v1`).
//!
//! winit can only ask for attention there: a window may take the focus only with a token that came
//! from the user's action, and winit has no way to use one it is given for a window that exists.

use std::cell::Cell;

use anyhow::{Context, Result, bail};
use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use slint::winit_030::winit::window::Window;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry::WlRegistry, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

struct State;

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(State: XdgActivationV1);

/// Prism's own objects on winit's connection.
struct Activation {
    connection: Connection,
    global: XdgActivationV1,
    _queue: EventQueue<State>,
}

thread_local! {
    /// Made once and never freed: the connection is closed before this thread's variables are dropped.
    static ACTIVATION: Cell<Option<&'static Activation>> = const { Cell::new(None) };
}

fn activation(display: RawDisplayHandle) -> Result<&'static Activation> {
    if let Some(made) = ACTIVATION.get() {
        return Ok(made);
    }
    let RawDisplayHandle::Wayland(display) = display else { bail!("this is not a Wayland window") };
    // SAFETY: winit's display lives as long as the event loop, and with it every window.
    let connection = Connection::from_backend(unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) });
    let (globals, queue) = registry_queue_init::<State>(&connection)?;
    let global = globals.bind(&queue.handle(), 1..=1, ()).context("the compositor has no xdg_activation_v1")?;
    let made: &'static Activation = Box::leak(Box::new(Activation { connection, global, _queue: queue }));
    ACTIVATION.set(Some(made));
    Ok(made)
}

/// Give `window` the focus. Fails on X11. Call on the thread of the window.
pub fn activate(window: &Window, token: String) -> Result<()> {
    let RawWindowHandle::Wayland(handle) = window.window_handle()?.as_raw() else { bail!("this is not a Wayland window") };
    let Activation { connection, global, .. } = activation(window.display_handle()?.as_raw())?;
    // SAFETY: the surface belongs to `window`, which is borrowed until the request is made.
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), handle.surface.as_ptr().cast()) }?;
    global.activate(token, &WlSurface::from_id(connection, id)?);
    connection.flush()?;
    Ok(())
}
