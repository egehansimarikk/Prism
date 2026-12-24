//! The per-page DevTools session: how Prism's content script, userscripts and
//! user styles get into pages, and how they talk back.
//!
//! Chromium keeps the scripts registered here and runs them in every new
//! document before the page's own code. Prism's script lives in an isolated
//! world named [`WORLD`]: it sees the page's DOM but not its JavaScript, and
//! the page sees neither the script nor the binding. `Runtime.enable` and
//! `Page.enable` are required: without them the scripts never run in a
//! navigated document and the binding is never installed.
//!
//! Cross-site frames are separate DevTools targets; they are attached
//! automatically, paused, given the same scripts and then released.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};

use cef::*;
use serde_json::{Value, json};

use super::client::EngineEvent;
use super::view::{View, ViewKind, lock};
use super::{emit, on_ui};

pub const WORLD: &str = "prism";
pub const BINDING: &str = "__prismSend";

type Reply = Box<dyn FnOnce(Result<Value, String>) + Send>;

#[derive(Default)]
pub struct Channel {
    next: AtomicI32,
    pending: Mutex<HashMap<i32, Reply>>,
    registration: Mutex<Option<Registration>>,
    /// Cross-site frames' sessions.
    sessions: Mutex<Vec<String>>,
    /// Identifiers of installed userscripts, per session ("" = the page itself).
    installed: Mutex<HashMap<String, Vec<String>>>,
    /// Isolated world of the top document; 0 = none yet.
    context: AtomicI64,
    /// Origin of each of the pages' own JavaScript contexts, as Chromium reports it.
    origins: Mutex<HashMap<i64, String>>,
    /// Id of the page's top frame, to tell its first paint from a sub-frame's.
    main_frame: Mutex<String>,
}

impl Channel {
    pub fn close(&self) {
        *lock(&self.registration) = None;
        lock(&self.sessions).clear();
        self.context.store(0, Ordering::Relaxed);
        lock(&self.origins).clear();
        for (_, reply) in lock(&self.pending).drain() {
            reply(Err("the page was closed".into()));
        }
    }

    pub fn main_context(&self) -> Option<i64> {
        Some(self.context.load(Ordering::Relaxed)).filter(|c| *c != 0)
    }
}

/// Where a message from a page came from; needed to answer it.
#[derive(Debug, Clone)]
pub struct Origin {
    pub session: Option<String>,
    pub context: i64,
}

wrap_dev_tools_message_observer! {
    struct Observer {
        view: View,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_message(&self, _browser: Option<&mut Browser>, message: Option<&[u8]>) -> i32 {
            if let Some(value) = message.and_then(|m| serde_json::from_slice::<Value>(m).ok()) {
                received(&self.view, value);
            }
            1
        }
    }
}

/// Start the session. `ready` runs once the scripts are registered.
pub fn attach(view: &View, ready: impl FnOnce() + Send + 'static) {
    let Some(host) = view.browser().and_then(|b| b.host()) else { return };
    *lock(&view.cdp.registration) = host.add_dev_tools_message_observer(Some(&mut Observer::new(view.clone())));
    if view.kind == ViewKind::Tab {
        // Cross-site frames only; workers and nested pages stay untouched.
        call(
            view,
            None,
            "Target.setAutoAttach",
            json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true,
                    "filter": [{ "type": "iframe", "exclude": false }, { "exclude": true }] }),
            |_| {},
        );
        set_up(view, None, ready);
    } else {
        set_color_scheme(view, None);
        ready();
    }
}

fn set_up(view: &View, session: Option<String>, ready: impl FnOnce() + Send + 'static) {
    // Both domains must be enabled: without `Runtime.enable` Chromium never installs the
    // binding in the isolated world of a new document, and without `Page.enable` it never runs
    // the new-document scripts after a navigation (they would only run in the initial
    // about:blank). Chromium logs two non-fatal `observer_list` reentrancy errors for `Page.enable`;
    // commands are queued onto the UI thread by `call`, which keeps it from crashing.
    call(view, session.clone(), "Runtime.enable", json!({}), |_| {});
    call(view, session.clone(), "Page.enable", json!({}), |_| {});
    if session.is_none() {
        // `firstPaint` ends the wait of `Surface::hold`.
        call(view, None, "Page.setLifecycleEventsEnabled", json!({ "enabled": true }), |_| {});
    }
    call(view, session.clone(), "Runtime.addBinding", json!({ "name": BINDING, "executionContextName": WORLD }), |_| {});
    for hook in [crate::extensions::content::media_hook(), crate::extensions::content::focus_hook()] {
        call(view, session.clone(), "Page.addScriptToEvaluateOnNewDocument", json!({ "source": hook, "runImmediately": true }), |_| {});
    }
    // WebHID, in the page's own world. Only the page's process gets the binding.
    if session.is_none() {
        call(view, None, "Runtime.addBinding", json!({ "name": crate::hid::bridge::binding() }), |_| {});
    }
    call(
        view,
        session.clone(),
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": crate::hid::bridge::hook(), "runImmediately": true }),
        |_| {},
    );
    set_color_scheme(view, session.clone());
    install_user_content(view, session.clone());
    let released = view.clone();
    call(
        view,
        session.clone(),
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": crate::extensions::content::script(), "worldName": WORLD, "runImmediately": true }),
        move |_| {
            if session.is_some() {
                call(&released, session, "Runtime.runIfWaitingForDebugger", json!({}), |_| {});
            }
            ready();
        },
    );
}

static DARK: AtomicBool = AtomicBool::new(false);

/// What `prefers-color-scheme` answers from now on; call [`refresh_color_scheme`] for open pages.
pub fn set_dark(dark: bool) {
    DARK.store(dark, Ordering::Relaxed);
}

pub fn is_dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

fn color_scheme_params() -> Value {
    let value = if DARK.load(Ordering::Relaxed) { "dark" } else { "light" };
    json!({ "features": [{ "name": "prefers-color-scheme", "value": value }] })
}

fn set_color_scheme(view: &View, session: Option<String>) {
    call(view, session, "Emulation.setEmulatedMedia", color_scheme_params(), |_| {});
}

/// Tell the page again what `prefers-color-scheme` answers; `done` runs once the page has drawn a
/// frame with it. A page that comes back from the back/forward cache, or is created for a
/// navigation, is in the browser's own scheme until Chromium puts the emulation back, so no frame
/// from before can be told from the page.
///
/// "Has drawn a frame": the command is answered when the page has taken the scheme, and two
/// animation frames later the first one with it is committed. That follows a busy page, which a
/// fixed wait would not. `done` also runs if the page cannot be asked; a page that never draws
/// (a hidden one) is left to the caller's time limit.
pub fn reapply_color_scheme(view: &View, done: impl FnOnce() + Send + 'static) {
    let view_for_frames = view.clone();
    call(view, None, "Emulation.setEmulatedMedia", color_scheme_params(), move |_| {
        call(
            &view_for_frames,
            None,
            "Runtime.evaluate",
            json!({
                "expression": "new Promise(done => requestAnimationFrame(() => requestAnimationFrame(() => done(0))))",
                "awaitPromise": true,
                "returnByValue": true,
            }),
            move |_| done(),
        );
    });
}

pub fn refresh_color_scheme(view: &View) {
    set_color_scheme(view, None);
    let sessions = lock(&view.cdp.sessions).clone();
    sessions.into_iter().for_each(|s| set_color_scheme(view, Some(s)));
}

/// (Re)register the enabled userscripts and styles; they apply from the next document on.
pub fn refresh_user_content(view: &View) {
    let sessions: Vec<Option<String>> =
        std::iter::once(None).chain(lock(&view.cdp.sessions).iter().cloned().map(Some)).collect();
    for session in sessions {
        let old = lock(&view.cdp.installed).remove(session.as_deref().unwrap_or_default()).unwrap_or_default();
        for identifier in old {
            call(view, session.clone(), "Page.removeScriptToEvaluateOnNewDocument", json!({ "identifier": identifier }), |_| {});
        }
        install_user_content(view, session);
    }
}

fn install_user_content(view: &View, session: Option<String>) {
    let Some(services) = crate::services::try_get() else { return };
    for script in services.userscripts.injections().iter() {
        if let Some((world, binding)) = &script.channel {
            call(view, session.clone(), "Runtime.addBinding", json!({ "name": binding, "executionContextName": world }), |_| {});
        }
        let mut params = json!({ "source": script.source });
        if let Some(world) = &script.world {
            params["worldName"] = world.as_str().into();
        }
        let (owner, key) = (view.clone(), session.clone().unwrap_or_default());
        call(view, session.clone(), "Page.addScriptToEvaluateOnNewDocument", params, move |reply| {
            if let Some(id) = reply.ok().and_then(|r| r["identifier"].as_str().map(String::from)) {
                lock(&owner.cdp.installed).entry(key).or_default().push(id);
            }
        });
    }
}

/// Send a command; `done` runs on CEF's UI thread.
pub fn call(
    view: &View,
    session: Option<String>,
    method: &str,
    params: Value,
    done: impl FnOnce(Result<Value, String>) + Send + 'static,
) {
    let id = view.cdp.next.fetch_add(1, Ordering::Relaxed) + 1;
    let mut message = json!({ "id": id, "method": method, "params": params });
    if let Some(session) = session {
        message["sessionId"] = session.into();
    }
    lock(&view.cdp.pending).insert(id, Box::new(done));
    let view = view.clone();
    let send = move || {
        let sent = view.browser().and_then(|b| b.host()).is_some_and(|host| {
            host.send_dev_tools_message(Some(message.to_string().as_bytes())) == 1
        });
        if !sent && let Some(reply) = lock(&view.cdp.pending).remove(&id) {
            reply(Err("the page is not available".into()));
        }
    };
    // Always queued: a command sent from inside an observer callback re-enters CEF.
    on_ui(send);
}

/// Answer a message: calls `globalThis.__prismReceive(json)` in the sender's world.
pub fn reply(view: &View, origin: &Origin, value: &Value) {
    reply_to(view, origin, "__prismReceive", value);
}

pub fn reply_to(view: &View, origin: &Origin, function: &str, value: &Value) {
    let literal = serde_json::to_string(&value.to_string()).unwrap_or_else(|_| "\"null\"".into());
    let params = json!({ "expression": format!("globalThis.{function}&&globalThis.{function}({literal})"), "contextId": origin.context });
    call(view, origin.session.clone(), "Runtime.evaluate", params, |_| {});
}

fn received(view: &View, mut message: Value) {
    if let Some(id) = message.get("id").and_then(Value::as_i64) {
        let reply = i32::try_from(id).ok().and_then(|id| lock(&view.cdp.pending).remove(&id));
        if let Some(reply) = reply {
            reply(match message.get("error") {
                Some(error) => Err(error["message"].as_str().unwrap_or("error").to_string()),
                None => Ok(message["result"].take()),
            });
        }
        return;
    }
    let session = message.get("sessionId").and_then(Value::as_str).map(String::from);
    let params = message["params"].take();
    match message["method"].as_str() {
        Some("Runtime.bindingCalled") => {
            let origin = Origin { session, context: params["executionContextId"].as_i64().unwrap_or(0) };
            let (Some(name), Some(payload)) = (params["name"].as_str(), params["payload"].as_str()) else { return };
            if name == BINDING {
                let Ok(body) = serde_json::from_str::<Value>(payload) else { return };
                if origin.session.is_none() && body["top"].as_bool() == Some(true) {
                    view.cdp.context.store(origin.context, Ordering::Relaxed);
                }
                crate::extensions::content::received(view, origin, body);
            } else if name == crate::hid::bridge::binding() {
                let site = lock(&view.cdp.origins).get(&origin.context).cloned();
                if let Some(site) = site.filter(|_| origin.session.is_none()) {
                    crate::hid::bridge::received(view, origin, site, payload);
                }
            } else if let Some(services) = crate::services::try_get() {
                services.userscripts.received(view, origin, name, payload);
            }
        }
        Some("Target.attachedToTarget") => {
            if let Some(child) = params["sessionId"].as_str() {
                lock(&view.cdp.sessions).push(child.to_string());
                set_up(view, Some(child.to_string()), || {});
            }
        }
        Some("Target.detachedFromTarget") => {
            if let Some(child) = params["sessionId"].as_str() {
                lock(&view.cdp.sessions).retain(|s| s != child);
                lock(&view.cdp.installed).remove(child);
            }
        }
        Some("Runtime.executionContextCreated") if session.is_none() => {
            let context = &params["context"];
            if context["auxData"]["isDefault"].as_bool() == Some(true)
                && let (Some(id), Some(site)) = (context["id"].as_i64(), context["origin"].as_str())
            {
                lock(&view.cdp.origins).insert(id, site.trim_end_matches('/').to_string());
            }
        }
        Some("Runtime.executionContextDestroyed") if session.is_none() => {
            if let Some(id) = params["executionContextId"].as_i64()
                && lock(&view.cdp.origins).remove(&id).is_some()
            {
                crate::hid::bridge::context_gone(view.id, Some(id));
            }
        }
        Some("Runtime.executionContextsCleared") if session.is_none() => {
            lock(&view.cdp.origins).clear();
            crate::hid::bridge::context_gone(view.id, None);
        }
        Some("Page.frameStartedNavigating") if session.is_none() => {
            // Before the page commits; see `View::navigation_started`.
            let top = lock(&view.cdp.main_frame).clone();
            let mine = top.is_empty() || params["frameId"].as_str() == Some(top.as_str());
            if mine && !matches!(params["navigationType"].as_str(), Some("sameDocument" | "historySameDocument")) {
                view.navigation_started();
            }
        }
        Some("Page.frameNavigated") if session.is_none() => {
            let frame = &params["frame"];
            if frame["parentId"].is_null()
                && let Some(id) = frame["id"].as_str()
            {
                *lock(&view.cdp.main_frame) = id.to_string();
            }
        }
        Some("Page.lifecycleEvent") if session.is_none() => {
            let top = lock(&view.cdp.main_frame).clone();
            let mine = top.is_empty() || params["frameId"].as_str() == Some(top.as_str());
            if mine && matches!(params["name"].as_str(), Some("firstPaint" | "firstContentfulPaint")) {
                view.release_frame();
            }
        }
        Some("Inspector.targetCrashed") => emit(EngineEvent::Crashed { view: view.id }),
        _ => {}
    }
}
