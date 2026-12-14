//! Keep WebKitGTK's harmless X errors away from winit.
//!
//! Xlib has a single process-global error handler, and winit owns it once the
//! Slint window exists. WebKitGTK routinely provokes errors on GDK's own X
//! connection (e.g. `GLXBadWindow` while probing GL surfaces), which GTK
//! normally swallows. Without intervention winit records them and later
//! *panics* inside an unrelated checked call such as `set_title`.
//!
//! winit exposes `register_xlib_error_hook` for exactly this (glutin uses it):
//! a hook returning `true` marks the error as handled. We claim every error
//! raised on GDK's connection, and once winit's own connection is known, every
//! error raised on any connection that is not winit's. (WebKit can fail on
//! GDK's connection before the first frame, while winit's pointer is still
//! unknown, which is why GDK's display is recorded right after `gtk::init`.)

use std::ffi::c_void;
use std::ptr;
use std::sync::Once;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use slint::winit_030::winit::platform::x11::register_xlib_error_hook;

static WINIT_DISPLAY: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static GDK_DISPLAY: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static SWALLOWED: AtomicU64 = AtomicU64::new(0);
static REGISTER: Once = Once::new();

/// Register the hook. Call right after `gtk::init()` succeeded, before the
/// Slint/winit backend starts.
pub fn install() {
    // SAFETY: GTK is initialised on this thread; the call only reads GDK's default display.
    let gdk = unsafe { gdk_x11_sys::gdk_x11_get_default_xdisplay() };
    GDK_DISPLAY.store(gdk.cast(), Ordering::Release);
    REGISTER.call_once(|| {
        register_xlib_error_hook(Box::new(|display, _event| {
            let winit = WINIT_DISPLAY.load(Ordering::Acquire);
            let gdk = GDK_DISPLAY.load(Ordering::Acquire);
            let foreign = (!gdk.is_null() && display == gdk) || (!winit.is_null() && display != winit);
            if !foreign {
                return false; // winit's own errors: let winit report them.
            }
            let n = SWALLOWED.fetch_add(1, Ordering::Relaxed);
            if cfg!(debug_assertions) && n < 5 {
                eprintln!("prism: ignored X error from GDK/WebKit connection");
            }
            true
        }));
    });
}

/// Tell the hook which Xlib `Display*` belongs to winit (the Slint window).
pub fn set_winit_display(display: *mut c_void) {
    WINIT_DISPLAY.store(display, Ordering::Release);
}
