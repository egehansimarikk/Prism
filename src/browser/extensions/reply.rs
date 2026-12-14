//! FFI for WebKit's script-message replies (WebKitGTK 2.40+), which
//! webkit2gtk 2.0.2 does not wrap.
//!
//! A handler registered with `register_script_message_handler_with_reply`
//! makes `window.webkit.messageHandlers.<name>.postMessage(x)` return a
//! Promise in that script world only. The UI process receives the message
//! through `script-message-with-reply-received::<name>` together with a
//! `WebKitScriptMessageReply`; answering it resolves the Promise in exactly
//! the frame that sent the message.

use std::cell::Cell;
use std::ffi::{CStr, CString, c_char};
use std::rc::Rc;

use glib::translate::{FromGlib, ToGlibPtr};
use gtk::glib;
use javascriptcore_rs_sys as jsc;
use webkit2gtk::UserContentManager;
use webkit2gtk::ffi as wk;

/// An unanswered script message. Answer it once with [`GmReply::send`]; if it
/// is dropped unanswered (tab closed, request refused) the page's Promise is
/// rejected. Clones share the same reply. UI thread only.
#[derive(Clone)]
pub struct GmReply(Rc<Inner>);

struct Inner {
    reply: Cell<*mut wk::WebKitScriptMessageReply>,
    context: *mut jsc::JSCContext,
}

impl std::fmt::Debug for GmReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.reply.get().is_null() { "GmReply(answered)" } else { "GmReply(pending)" })
    }
}

impl GmReply {
    /// Resolve the page's Promise with `json` (a string the prelude parses).
    pub fn send(&self, json: &str) {
        let reply = self.0.reply.replace(std::ptr::null_mut());
        if reply.is_null() {
            return;
        }
        let text = CString::new(json.replace('\0', "")).unwrap_or_default();
        // SAFETY: `reply` and `context` were ref'd when the message arrived and
        // are only used on the UI thread; the new value is unref'd after the
        // reply took its own reference.
        unsafe {
            let value = jsc::jsc_value_new_string(self.0.context, text.as_ptr());
            wk::webkit_script_message_reply_return_value(reply, value.cast());
            glib::gobject_ffi::g_object_unref(value.cast());
            wk::webkit_script_message_reply_unref(reply);
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let reply = self.reply.replace(std::ptr::null_mut());
        // SAFETY: both pointers hold the references taken in `trampoline`.
        unsafe {
            if !reply.is_null() {
                let msg = c"Prism: the request was cancelled";
                wk::webkit_script_message_reply_return_error_message(reply, msg.as_ptr());
                wk::webkit_script_message_reply_unref(reply);
            }
            glib::gobject_ffi::g_object_unref(self.context.cast());
        }
    }
}

type Callback = Box<dyn Fn(String, GmReply)>;

unsafe extern "C" fn trampoline(
    _manager: *mut wk::WebKitUserContentManager,
    value: *mut jsc::JSCValue,
    reply: *mut wk::WebKitScriptMessageReply,
    data: glib::ffi::gpointer,
) -> glib::ffi::gboolean {
    // SAFETY: `data` is the boxed callback installed by `connect`, alive until
    // `destroy` runs; `value` and `reply` are valid for this call.
    unsafe {
        let callback = &*(data as *const Callback);
        let raw: *mut c_char = jsc::jsc_value_to_string(value);
        let body = if raw.is_null() { String::new() } else { CStr::from_ptr(raw).to_string_lossy().into_owned() };
        glib::ffi::g_free(raw.cast());
        let context = jsc::jsc_value_get_context(value);
        glib::gobject_ffi::g_object_ref(context.cast());
        wk::webkit_script_message_reply_ref(reply);
        callback(body, GmReply(Rc::new(Inner { reply: Cell::new(reply), context })));
    }
    glib::ffi::GTRUE
}

unsafe extern "C" fn destroy(data: glib::ffi::gpointer, _closure: *mut glib::gobject_ffi::GClosure) {
    // SAFETY: `data` came from `Box::into_raw` in `connect` and is freed once.
    unsafe { drop(Box::from_raw(data as *mut Callback)) };
}

/// Call `f(message, reply)` for every message posted to `handler` (a name
/// registered with a reply). Disconnect with `ObjectExt::disconnect`.
pub fn connect(manager: &UserContentManager, handler: &str, f: impl Fn(String, GmReply) + 'static) -> glib::SignalHandlerId {
    let signal = CString::new(format!("script-message-with-reply-received::{handler}")).unwrap_or_default();
    let callback: Callback = Box::new(f);
    let data = Box::into_raw(Box::new(callback));
    let instance: *mut wk::WebKitUserContentManager = manager.to_glib_none().0;
    // SAFETY: the trampoline's signature matches the signal's C signature
    // (manager, JSCValue*, WebKitScriptMessageReply*, user_data) -> gboolean.
    unsafe {
        let handler: unsafe extern "C" fn(
            *mut wk::WebKitUserContentManager,
            *mut jsc::JSCValue,
            *mut wk::WebKitScriptMessageReply,
            glib::ffi::gpointer,
        ) -> glib::ffi::gboolean = trampoline;
        let id = glib::gobject_ffi::g_signal_connect_data(
            instance.cast(),
            signal.as_ptr(),
            Some(std::mem::transmute::<*const (), unsafe extern "C" fn()>(handler as *const ())),
            data.cast(),
            Some(destroy),
            0,
        );
        glib::SignalHandlerId::from_glib(id)
    }
}
