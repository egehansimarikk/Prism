//! The Greasemonkey/Tampermonkey API: the JS prelude every userscript is
//! wrapped in, the message protocol between an isolated-world script and Rust,
//! and `GM_xmlhttpRequest`, which Rust performs with reqwest under a policy.
//!
//! Trust model: a script that uses privileged grants runs in its own WebKit
//! script world and talks to Rust through a reply handler registered only in
//! that world (see `reply.rs`). The page cannot reach that world, and Rust
//! knows which script sent a message from the handler it arrived on, so every
//! request is checked against that script's own grants and `@connect` list.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::meta::{Meta, RunAt};

/// Largest message a script may send (request bodies included).
pub const MAX_MESSAGE_BYTES: usize = 16 << 20;
/// Largest response body handed back to a script.
pub const MAX_RESPONSE_BYTES: usize = 16 << 20;
/// One stored value, and all of a script's values together.
pub const MAX_VALUE_BYTES: usize = 1 << 20;
pub const MAX_STORAGE_BYTES: usize = 5 << 20;
/// Concurrent `GM_xmlhttpRequest`s per script.
pub const MAX_INFLIGHT: usize = 6;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REDIRECTS: usize = 10;

// ---------------------------------------------------------------------------
// Script assembly
// ---------------------------------------------------------------------------

/// Everything needed to turn a userscript into the source WebKit injects.
pub struct ScriptBuild<'a> {
    pub meta: &'a Meta,
    pub uuid: &'a str,
    pub source: &'a str,
    /// `@require` contents, in order.
    pub requires: &'a [String],
    /// `@resource` name → (MIME type, base64 data).
    pub resources: &'a HashMap<String, (String, String)>,
    /// Stored values (isolated world only; the page world starts empty).
    pub values: &'a Map<String, Value>,
    /// Run in the isolated world with the Rust channel.
    pub isolated: bool,
    /// Name of the world-scoped reply handler.
    pub handler: &'a str,
    /// JS expression from the matcher; the script runs only when it is true.
    pub guard: Option<&'a str>,
    pub run_at: RunAt,
}

/// JSON safe to splice into JS source (no `</script>`, no U+2028/9 surprises).
fn js_json(value: &impl Serialize) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "null".into())
        .replace('<', "\\u003c")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn gm_info(b: &ScriptBuild) -> Value {
    let m = b.meta;
    let resources: Vec<Value> = m.resources.iter().map(|r| serde_json::json!({ "name": r.name, "url": r.url })).collect();
    serde_json::json!({
        "script": {
            "uuid": b.uuid,
            "name": m.name,
            "namespace": m.namespace,
            "version": m.version,
            "description": m.description,
            "author": m.author,
            "homepage": m.homepage,
            "matches": m.matches,
            "includes": m.includes,
            "excludes": m.excludes,
            "exclude-matches": m.exclude_matches,
            "grant": m.grants,
            "connects": m.connects,
            "resources": resources,
            "require": m.requires,
            "run-at": b.run_at.as_str(),
            "noframes": m.noframes,
        },
        "scriptHandler": "Prism",
        "version": env!("CARGO_PKG_VERSION"),
        "injectInto": if b.isolated { "content" } else { "page" },
        "isIncognito": false,
    })
}

/// The complete source of one userscript, ready for a WebKit `UserScript`.
pub fn build_script(b: &ScriptBuild) -> String {
    let empty = Map::new();
    let values = if b.isolated { b.values } else { &empty };
    let resources: HashMap<&String, [&String; 2]> = b.resources.iter().map(|(k, (mime, data))| (k, [mime, data])).collect();
    // One pass: text from the script (its name, stored values) is never re-scanned for placeholders.
    let prelude = crate::browser::scripts::fill(
        PRELUDE,
        &[
            ("__GUARD__", b.guard.unwrap_or("true")),
            ("__INFO__", &js_json(&gm_info(b))),
            ("__VALUES__", &js_json(values)),
            ("__RESOURCES__", &js_json(&resources)),
            ("__ISOLATED__", if b.isolated { "true" } else { "false" }),
            ("__HANDLER__", &js_json(&b.handler)),
        ],
    );
    let schedule = match b.run_at {
        RunAt::DocumentStart | RunAt::DocumentEnd => "__prismStart();",
        RunAt::DocumentIdle | RunAt::ContextMenu => "setTimeout(__prismStart, 0);",
        RunAt::DocumentBody => {
            "if (document.body) __prismStart(); else { var __prismMo = new MutationObserver(function () { \
             if (document.body) { __prismMo.disconnect(); __prismStart(); } }); \
             __prismMo.observe(document.documentElement || document, { childList: true, subtree: true }); }"
        }
    };
    let mut out = String::with_capacity(prelude.len() + b.source.len() + 512);
    out.push_str(&prelude);
    out.push_str("function __prismRun() {\n");
    for require in b.requires {
        out.push_str(require);
        out.push_str("\n;\n");
    }
    out.push_str(b.source);
    out.push_str("\n}\nfunction __prismStart() { try { __prismRun.call(window); } catch (e) { console.error(\"[\" + __prismName + \"]\", e); } }\n");
    out.push_str(schedule);
    out.push_str("\n})();\n//# sourceURL=prism-userscript/");
    out.push_str(&b.meta.display_name().replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_"));
    out.push_str(".user.js\n");
    out
}

/// WebKit injection time for a `@run-at`: `true` = document start.
pub fn injects_at_start(run_at: RunAt) -> bool {
    matches!(run_at, RunAt::DocumentStart | RunAt::DocumentBody)
}

const PRELUDE: &str = r#"(function () {
if (!(__GUARD__)) return;
var __prismInfo = __INFO__;
var __prismVals = __VALUES__;
var __prismRes = __RESOURCES__;
var __prismName = __prismInfo.script.name;
var __prismHandler = null;
if (__ISOLATED__) { try { __prismHandler = window.webkit.messageHandlers[__HANDLER__]; } catch (e) {} }
function __prismCall(msg) {
  if (!__prismHandler) return Promise.reject(new Error("Prism: this API needs the script's own world (@inject-into content)"));
  return Promise.resolve(__prismHandler.postMessage(JSON.stringify(msg))).then(function (r) {
    var v = typeof r === "string" ? JSON.parse(r) : r;
    if (v && v.error) { var err = new Error(v.error); err.kind = v.kind || "error"; throw err; }
    return v;
  });
}
function __prismClone(v) { return v === undefined ? undefined : JSON.parse(JSON.stringify(v)); }
var __prismPending = null, __prismListeners = {}, __prismListenerId = 0, __prismMenuId = 0;
function __prismFlush() {
  var p = __prismPending; __prismPending = null;
  if (p) __prismCall({ op: "storage", set: p.set, del: p.del }).catch(function (e) { console.error("[" + __prismName + "] storage:", e.message); });
}
function __prismQueue(key, value, del) {
  if (!__prismHandler) return;
  if (!__prismPending) { __prismPending = { set: {}, del: [] }; Promise.resolve().then(__prismFlush); }
  var i = __prismPending.del.indexOf(key);
  if (del) { delete __prismPending.set[key]; if (i < 0) __prismPending.del.push(key); }
  else { __prismPending.set[key] = value; if (i >= 0) __prismPending.del.splice(i, 1); }
}
function __prismNotify(key, oldValue, newValue) {
  for (var id in __prismListeners) {
    var l = __prismListeners[id];
    if (l.key === key) { try { l.fn(key, oldValue, newValue, false); } catch (e) { console.error(e); } }
  }
}
function __prismB64ToBytes(b64) { var bin = atob(b64 || ""); var out = new Uint8Array(bin.length); for (var i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i); return out; }
function __prismBytesToB64(bytes) { var s = ""; for (var i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000)); return btoa(s); }
function __prismBody(data) {
  if (data === undefined || data === null) return Promise.resolve(null);
  if (typeof data === "string") return Promise.resolve({ text: data });
  if (typeof URLSearchParams !== "undefined" && data instanceof URLSearchParams) return Promise.resolve({ text: data.toString(), type: "application/x-www-form-urlencoded;charset=UTF-8" });
  if (data instanceof ArrayBuffer) return Promise.resolve({ b64: __prismBytesToB64(new Uint8Array(data)) });
  if (ArrayBuffer.isView(data)) return Promise.resolve({ b64: __prismBytesToB64(new Uint8Array(data.buffer, data.byteOffset, data.byteLength)) });
  if (typeof FormData !== "undefined" && data instanceof FormData) {
    var r = new Response(data), t = r.headers.get("content-type");
    return r.arrayBuffer().then(function (b) { return { b64: __prismBytesToB64(new Uint8Array(b)), type: t }; });
  }
  if (typeof Blob !== "undefined" && data instanceof Blob) return data.arrayBuffer().then(function (b) { return { b64: __prismBytesToB64(new Uint8Array(b)), type: data.type || null }; });
  return Promise.resolve({ text: String(data) });
}

var unsafeWindow = window;
var GM_info = __prismInfo;
var GM_log = console.log.bind(console);
function GM_getValue(key, def) { key = String(key); return Object.prototype.hasOwnProperty.call(__prismVals, key) ? __prismClone(__prismVals[key]) : def; }
function GM_deleteValue(key) { key = String(key); var old = __prismVals[key]; delete __prismVals[key]; __prismQueue(key, null, true); __prismNotify(key, old, undefined); }
function GM_setValue(key, value) {
  key = String(key);
  if (value === undefined) { GM_deleteValue(key); return; }
  var json;
  try { json = JSON.parse(JSON.stringify(value)); } catch (e) { throw new TypeError("GM_setValue: the value cannot be stored"); }
  var old = __prismVals[key];
  __prismVals[key] = json;
  __prismQueue(key, json, false);
  __prismNotify(key, old, __prismClone(json));
}
function GM_listValues() { return Object.keys(__prismVals); }
function GM_getValues(keys) {
  var out = {};
  if (Array.isArray(keys)) keys.forEach(function (k) { if (Object.prototype.hasOwnProperty.call(__prismVals, k)) out[k] = GM_getValue(k); });
  else if (keys && typeof keys === "object") for (var k in keys) out[k] = GM_getValue(k, keys[k]);
  return out;
}
function GM_setValues(values) { for (var k in values) GM_setValue(k, values[k]); }
function GM_deleteValues(keys) { (keys || []).forEach(function (k) { GM_deleteValue(k); }); }
function GM_addValueChangeListener(key, fn) { var id = ++__prismListenerId; __prismListeners[id] = { key: String(key), fn: fn }; return id; }
function GM_removeValueChangeListener(id) { delete __prismListeners[id]; }
function GM_addStyle(css) {
  css = String(css);
  // A constructed sheet is not an inline <style>, so a page CSP does not block it.
  try {
    if (typeof CSSStyleSheet === "function" && "adoptedStyleSheets" in document) {
      var sheet = new CSSStyleSheet();
      sheet.replaceSync(css);
      document.adoptedStyleSheets = document.adoptedStyleSheets.concat([sheet]);
      try {
        Object.defineProperty(sheet, "textContent", { get: function () { return css; }, set: function (v) { css = String(v); sheet.replaceSync(css); } });
        sheet.remove = function () { document.adoptedStyleSheets = document.adoptedStyleSheets.filter(function (s) { return s !== sheet; }); };
      } catch (e) {}
      return sheet;
    }
  } catch (e) {}
  var el = document.createElement("style");
  el.textContent = css;
  (document.head || document.documentElement).appendChild(el);
  return el;
}
function GM_addElement(a, b, c) {
  var parent = typeof a === "string" ? null : a, tag = typeof a === "string" ? a : b, attrs = (typeof a === "string" ? b : c) || {};
  var el = document.createElement(tag);
  for (var k in attrs) { if (k === "textContent") el.textContent = attrs[k]; else el.setAttribute(k, attrs[k]); }
  (parent || document.head || document.body || document.documentElement).appendChild(el);
  return el;
}
var __prismXhrId = 0;
function GM_xmlhttpRequest(d) {
  d = d || {};
  var id = ++__prismXhrId, finished = false, rt = String(d.responseType || "").toLowerCase();
  function fire(name, resp) {
    var f = d[name];
    if (typeof f === "function") { try { f.call(d, resp); } catch (e) { console.error("[" + __prismName + "] " + name + ":", e); } }
  }
  function base(extra) {
    var r = { readyState: 4, status: 0, statusText: "", responseHeaders: "", finalUrl: "", response: null, responseText: "", responseXML: null, context: d.context };
    for (var k in extra) r[k] = extra[k];
    return r;
  }
  function fail(message, kind) {
    if (finished) return;
    finished = true;
    var resp = base({ error: message, statusText: message });
    fire(kind === "timeout" ? "ontimeout" : "onerror", resp);
    fire("onloadend", resp);
  }
  var url;
  try { url = new URL(String(d.url), location.href).href; } catch (e) { setTimeout(function () { fail("Invalid URL", "error"); }, 0); return { abort: function () {} }; }
  __prismBody(d.data).then(function (body) {
    if (finished) return null;
    return __prismCall({
      op: "xhr", id: id, method: String(d.method || "GET").toUpperCase(), url: url, headers: d.headers || {}, body: body,
      timeout: Number(d.timeout) || 0, binary: rt === "arraybuffer" || rt === "blob", page: location.href,
      user: d.user || null, password: d.password || null
    });
  }).then(function (r) {
    if (finished || !r) return;
    finished = true;
    var text = r.text || "", mime = String(d.overrideMimeType || r.contentType || "").split(";")[0].trim();
    var resp = base({ status: r.status, statusText: r.statusText || "", responseHeaders: r.headers || "", finalUrl: r.finalUrl || url, responseText: text });
    if (rt === "json") { try { resp.response = JSON.parse(text); } catch (e) { resp.response = null; } }
    else if (rt === "arraybuffer") resp.response = __prismB64ToBytes(r.b64).buffer;
    else if (rt === "blob") resp.response = new Blob([__prismB64ToBytes(r.b64)], { type: mime });
    else if (rt === "document") { try { resp.response = new DOMParser().parseFromString(text, /xml/.test(mime) ? mime : "text/html"); } catch (e) {} resp.responseXML = resp.response; }
    else resp.response = text;
    fire("onreadystatechange", resp);
    fire("onload", resp);
    fire("onloadend", resp);
  }, function (e) { fail(e.message, e.kind); });
  return {
    abort: function () {
      if (finished) return;
      finished = true;
      __prismCall({ op: "abort", id: id }).catch(function () {});
      var resp = base({ statusText: "aborted" });
      fire("onabort", resp);
      fire("onloadend", resp);
    }
  };
}
function GM_openInTab(url, options) {
  var tab = { closed: false, onclose: null, close: function () {} };
  try { __prismCall({ op: "open_tab", url: new URL(String(url), location.href).href }).catch(function (e) { console.error("[" + __prismName + "] GM_openInTab:", e.message); }); } catch (e) {}
  return tab;
}
function GM_getResourceText(name) { var r = __prismRes[name]; return r ? new TextDecoder().decode(__prismB64ToBytes(r[1])) : null; }
function GM_getResourceURL(name) { var r = __prismRes[name]; return r ? "data:" + r[0] + ";base64," + r[1] : null; }
var __prismMenus = {};
function GM_registerMenuCommand(caption, fn, opts) {
  var id = opts && typeof opts === "object" && opts.id != null ? String(opts.id) : String(++__prismMenuId);
  if (typeof fn !== "function") return id;
  __prismMenus[id] = fn;
  // Site Info lists the commands of the top document (the one it runs them in).
  if (__prismHandler && window.top === window) __prismCall({ op: "menu", id: id, caption: String(caption) }).catch(function () {});
  return id;
}
function GM_unregisterMenuCommand(id) {
  delete __prismMenus[String(id)];
  if (__prismHandler && window.top === window) __prismCall({ op: "menu", id: String(id), caption: null }).catch(function () {});
}
if (__ISOLATED__) {
  // Called by Prism (Site Info) in this script's world only.
  window.__prismRunMenu = function (id) {
    var f = __prismMenus[String(id)];
    if (f) { try { f(new MouseEvent("click")); } catch (e) { console.error("[" + __prismName + "] menu command:", e); } }
  };
}
function GM_notification(details, title) {
  var text = typeof details === "object" && details ? details.text : details;
  console.info("[" + __prismName + "] notification:", title || "", text || "");
}
function GM_setClipboard(data) { try { navigator.clipboard.writeText(String(data)).catch(function () {}); } catch (e) {} }
var GM = Object.freeze({
  info: GM_info,
  log: GM_log,
  getValue: function (k, d) { return Promise.resolve(GM_getValue(k, d)); },
  setValue: function (k, v) { return Promise.resolve(GM_setValue(k, v)); },
  deleteValue: function (k) { return Promise.resolve(GM_deleteValue(k)); },
  listValues: function () { return Promise.resolve(GM_listValues()); },
  getValues: function (k) { return Promise.resolve(GM_getValues(k)); },
  setValues: function (v) { return Promise.resolve(GM_setValues(v)); },
  deleteValues: function (k) { return Promise.resolve(GM_deleteValues(k)); },
  addValueChangeListener: function (k, f) { return Promise.resolve(GM_addValueChangeListener(k, f)); },
  removeValueChangeListener: function (i) { return Promise.resolve(GM_removeValueChangeListener(i)); },
  addStyle: function (c) { return Promise.resolve(GM_addStyle(c)); },
  addElement: function (a, b, c) { return Promise.resolve(GM_addElement(a, b, c)); },
  openInTab: function (u, o) { return Promise.resolve(GM_openInTab(u, o)); },
  getResourceText: function (n) { return Promise.resolve(GM_getResourceText(n)); },
  getResourceUrl: function (n) { return Promise.resolve(GM_getResourceURL(n)); },
  registerMenuCommand: function (c, f) { return Promise.resolve(GM_registerMenuCommand(c, f)); },
  unregisterMenuCommand: function (i) { return Promise.resolve(GM_unregisterMenuCommand(i)); },
  notification: function (d, t) { return Promise.resolve(GM_notification(d, t)); },
  setClipboard: function (d) { return Promise.resolve(GM_setClipboard(d)); },
  xmlHttpRequest: function (d) {
    var handle;
    var p = new Promise(function (resolve, reject) {
      var o = Object.assign({}, d);
      o.onload = function (r) { if (d.onload) d.onload(r); resolve(r); };
      o.onerror = function (r) { if (d.onerror) d.onerror(r); reject(r); };
      o.ontimeout = function (r) { if (d.ontimeout) d.ontimeout(r); reject(r); };
      o.onabort = function (r) { if (d.onabort) d.onabort(r); reject(r); };
      handle = GM_xmlhttpRequest(o);
    });
    p.abort = function () { if (handle) handle.abort(); };
    return p;
  }
});
"#;

// ---------------------------------------------------------------------------
// Messages from a script
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GmRequest {
    /// Batched `GM_setValue` / `GM_deleteValue`.
    Storage {
        #[serde(default)]
        set: Map<String, Value>,
        #[serde(default)]
        del: Vec<String>,
    },
    Xhr(XhrRequest),
    Abort { id: u64 },
    OpenTab { url: String },
    /// `GM_registerMenuCommand` (caption) / `GM_unregisterMenuCommand` (no caption).
    Menu {
        id: String,
        #[serde(default)]
        caption: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct XhrBody {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub b64: Option<String>,
    #[serde(default, rename = "type")]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct XhrRequest {
    pub id: u64,
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Map<String, Value>,
    #[serde(default)]
    pub body: Option<XhrBody>,
    /// Milliseconds; 0 = default.
    #[serde(default)]
    pub timeout: f64,
    /// Return the body as base64 (`arraybuffer` / `blob`).
    #[serde(default)]
    pub binary: bool,
    /// The page the script runs on (for `@connect self`).
    #[serde(default)]
    pub page: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

pub fn parse_request(body: &str) -> Result<GmRequest, String> {
    if body.len() > MAX_MESSAGE_BYTES {
        return Err("message too large".into());
    }
    serde_json::from_str(body).map_err(|e| format!("malformed message: {e}"))
}

/// The JSON a script receives when a request fails.
pub fn error_reply(message: &str, kind: &str) -> String {
    serde_json::json!({ "error": message, "kind": kind }).to_string()
}

pub fn ok_reply() -> String {
    "{\"ok\":true}".into()
}

/// Size of a value as stored (its JSON text).
pub fn value_size(value: &Value) -> usize {
    serde_json::to_string(value).map(|s| s.len()).unwrap_or(usize::MAX)
}

// ---------------------------------------------------------------------------
// GM_xmlhttpRequest policy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denied {
    Scheme,
    /// Not covered by `@connect` or the user's approvals.
    NotConnected(String),
    /// Loopback / private / link-local without an explicit `@connect`.
    PrivateNetwork(String),
}

impl Denied {
    pub fn message(&self) -> String {
        match self {
            Denied::Scheme => "Only http and https requests are allowed.".into(),
            Denied::NotConnected(h) => format!("{h} is not listed in @connect."),
            Denied::PrivateNetwork(h) => format!("{h} is on the local network; it must be named in @connect."),
        }
    }
}

/// Owned and `Send`: travels with the request to the I/O thread (redirects are checked too).
#[derive(Debug, Clone, Default)]
pub struct XhrPolicy {
    pub connects: Vec<String>,
    pub approved: Vec<String>,
    pub page: String,
}

/// Loopback, private, link-local, unique-local, `localhost` and `.local` names.
pub fn is_local_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => {
            let d = d.to_ascii_lowercase();
            d == "localhost" || d.ends_with(".localhost") || d.ends_with(".local") || d.ends_with(".internal")
        }
        // 100.64.0.0/10 is carrier-grade NAT space.
        url::Host::Ipv4(ip) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified() || (ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64)
        }
        url::Host::Ipv6(ip) => {
            ip.is_loopback() || ip.is_unspecified() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80
                || ip.to_ipv4_mapped().is_some_and(|v4| is_local_host(&url::Host::Ipv4(v4)))
        }
    }
}

fn host_matches(host: &str, entry: &str) -> bool {
    let entry = entry.trim().trim_start_matches("*.").trim_start_matches('.').to_ascii_lowercase();
    if entry.is_empty() {
        return false;
    }
    if host.parse::<IpAddr>().is_ok() || entry.parse::<IpAddr>().is_ok() {
        return host == entry.trim_start_matches('[').trim_end_matches(']');
    }
    host == entry || host.ends_with(&format!(".{entry}"))
}

impl XhrPolicy {
    pub fn check(&self, target: &url::Url) -> Result<(), Denied> {
        if !matches!(target.scheme(), "http" | "https") {
            return Err(Denied::Scheme);
        }
        let Some(host) = target.host() else { return Err(Denied::Scheme) };
        let name = target.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
        let page_host = url::Url::parse(&self.page).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase));
        let mut explicit = false;
        let mut wildcard = false;
        for entry in self.connects.iter().chain(&self.approved) {
            match entry.trim() {
                "*" => wildcard = true,
                "self" => explicit |= page_host.as_deref() == Some(name.as_str()),
                e => explicit |= host_matches(&name, e),
            }
        }
        if is_local_host(&host) {
            return if explicit { Ok(()) } else { Err(Denied::PrivateNetwork(name)) };
        }
        if explicit || wildcard { Ok(()) } else { Err(Denied::NotConnected(name)) }
    }
}

// ---------------------------------------------------------------------------
// GM_xmlhttpRequest execution (I/O thread)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct XhrResponse {
    pub status: u16,
    pub status_text: String,
    pub headers: String,
    pub final_url: String,
    pub content_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub b64: Option<String>,
}

/// Failure: (kind, message) where kind is `error` or `timeout`.
pub type XhrError = (&'static str, String);

/// Request headers a script may not set (they belong to the HTTP stack or carry identity).
fn header_allowed(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    !(matches!(
        n.as_str(),
        "host" | "content-length" | "cookie" | "cookie2" | "connection" | "keep-alive" | "transfer-encoding" | "te" | "trailer" | "upgrade" | "expect"
    ) || n.starts_with("proxy-")
        || n.starts_with("sec-"))
}

/// The client for script requests: no cookies (requests are anonymous) and no
/// automatic redirects, so each hop is checked against the policy.
pub fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Prism/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .build()
}

pub async fn execute(client: &reqwest::Client, req: XhrRequest, policy: XhrPolicy) -> Result<XhrResponse, XhrError> {
    let timeout = if req.timeout > 0.0 { Duration::from_millis(req.timeout as u64).min(MAX_TIMEOUT) } else { DEFAULT_TIMEOUT };
    match tokio::time::timeout(timeout, run(client, req, policy)).await {
        Ok(result) => result,
        Err(_) => Err(("timeout", "The request timed out.".into())),
    }
}

async fn run(client: &reqwest::Client, req: XhrRequest, policy: XhrPolicy) -> Result<XhrResponse, XhrError> {
    let fail = |m: String| ("error", m);
    let mut method = reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|_| fail("Invalid method.".into()))?;
    if matches!(method.as_str(), "CONNECT" | "TRACE" | "TRACK") {
        return Err(fail(format!("{method} is not allowed.")));
    }
    let mut url = url::Url::parse(&req.url).map_err(|_| fail("Invalid URL.".into()))?;
    let mut body: Option<Vec<u8>> = match &req.body {
        Some(XhrBody { b64: Some(b64), .. }) => {
            Some(base64::engine::general_purpose::STANDARD.decode(b64).map_err(|_| fail("Invalid request body.".into()))?)
        }
        Some(XhrBody { text: Some(text), .. }) => Some(text.clone().into_bytes()),
        _ => None,
    };
    let body_type = req.body.as_ref().and_then(|b| b.content_type.clone());

    for _hop in 0..=MAX_REDIRECTS {
        policy.check(&url).map_err(|d| fail(d.message()))?;
        let mut builder = client.request(method.clone(), url.clone());
        let mut has_content_type = false;
        for (name, value) in &req.headers {
            if !header_allowed(name) {
                continue;
            }
            let value = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
            has_content_type |= name.eq_ignore_ascii_case("content-type");
            builder = builder.header(name.as_str(), value);
        }
        if let Some(user) = &req.user {
            builder = builder.basic_auth(user, req.password.as_ref());
        }
        if let Some(bytes) = &body {
            if !has_content_type {
                if let Some(t) = &body_type {
                    builder = builder.header("content-type", t.as_str());
                }
            }
            builder = builder.body(bytes.clone());
        }
        let mut response = builder.send().await.map_err(|e| fail(format!("{}", e.without_url())))?;
        let status = response.status();
        if status.is_redirection() {
            if let Some(location) = response.headers().get(reqwest::header::LOCATION).and_then(|l| l.to_str().ok()) {
                url = url.join(location).map_err(|_| fail("Invalid redirect.".into()))?;
                if status == reqwest::StatusCode::SEE_OTHER
                    || (matches!(status.as_u16(), 301 | 302) && method == reqwest::Method::POST)
                {
                    method = reqwest::Method::GET;
                    body = None;
                }
                continue;
            }
        }
        let headers: String = response
            .headers()
            .iter()
            .map(|(k, v)| format!("{}: {}\r\n", k.as_str(), String::from_utf8_lossy(v.as_bytes())))
            .collect();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| fail(format!("{}", e.without_url())))? {
            if data.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(fail("The response is larger than 16 MiB.".into()));
            }
            data.extend_from_slice(&chunk);
        }
        let (text, b64) = if req.binary {
            (None, Some(base64::engine::general_purpose::STANDARD.encode(&data)))
        } else {
            (Some(decode_text(&data, &content_type)), None)
        };
        return Ok(XhrResponse {
            status: status.as_u16(),
            status_text: status.canonical_reason().unwrap_or_default().to_string(),
            headers,
            final_url: url.to_string(),
            content_type,
            text,
            b64,
        });
    }
    Err(fail("Too many redirects.".into()))
}

/// UTF-8 unless the response says Latin-1/Windows-1252.
fn decode_text(data: &[u8], content_type: &str) -> String {
    let ct = content_type.to_ascii_lowercase();
    let charset = ct.split("charset=").nth(1).map(|c| c.trim_matches(['"', ' ', ';']).to_string()).unwrap_or_default();
    if matches!(charset.as_str(), "iso-8859-1" | "latin1" | "windows-1252" | "us-ascii") {
        data.iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::extensions::meta;

    fn policy(connects: &[&str], page: &str) -> XhrPolicy {
        XhrPolicy { connects: connects.iter().map(|s| s.to_string()).collect(), approved: Vec::new(), page: page.into() }
    }

    fn u(s: &str) -> url::Url {
        url::Url::parse(s).unwrap()
    }

    #[test]
    fn connect_policy() {
        let p = policy(&["returnyoutubedislikeapi.com", "self"], "https://www.youtube.com/watch?v=1");
        assert_eq!(p.check(&u("https://returnyoutubedislikeapi.com/votes")), Ok(()));
        assert_eq!(p.check(&u("https://api.returnyoutubedislikeapi.com/x")), Ok(()), "subdomains of a listed host");
        assert_eq!(p.check(&u("https://www.youtube.com/api")), Ok(()), "self is the page's host");
        assert_eq!(p.check(&u("https://evil.test/")), Err(Denied::NotConnected("evil.test".into())));
        assert_eq!(p.check(&u("file:///etc/passwd")), Err(Denied::Scheme));
        assert_eq!(p.check(&u("ftp://x.test/")), Err(Denied::Scheme));

        let any = policy(&["*"], "https://a.test/");
        assert_eq!(any.check(&u("https://anything.test/")), Ok(()));
        for local in ["http://127.0.0.1:8080/", "http://localhost/", "http://192.168.1.1/", "http://[::1]/", "http://printer.local/", "http://169.254.169.254/latest", "http://[::ffff:10.0.0.1]/"] {
            assert!(matches!(any.check(&u(local)), Err(Denied::PrivateNetwork(_))), "{local} needs an explicit @connect");
        }
        let lan = policy(&["192.168.1.1", "localhost"], "https://a.test/");
        assert_eq!(lan.check(&u("http://192.168.1.1/api")), Ok(()));
        assert_eq!(lan.check(&u("http://localhost:3000/")), Ok(()));

        let mut approved = policy(&[], "https://a.test/");
        assert!(approved.check(&u("https://b.test/")).is_err(), "no @connect: nothing is allowed");
        approved.approved.push("b.test".into());
        assert_eq!(approved.check(&u("https://b.test/")), Ok(()));
    }

    #[test]
    fn requests_parse() {
        let r = parse_request(r#"{"op":"storage","set":{"a":1,"b":{"x":[1]}},"del":["c"]}"#).unwrap();
        assert!(matches!(r, GmRequest::Storage { ref set, ref del } if set.len() == 2 && del == &["c"]));
        let x = parse_request(
            r#"{"op":"xhr","id":3,"method":"POST","url":"https://a.test/","headers":{"X-A":"1","N":2},"body":{"text":"hi"},"timeout":0,"binary":false,"page":"https://p.test/","user":null,"password":null}"#,
        )
        .unwrap();
        let GmRequest::Xhr(x) = x else { panic!("not an xhr") };
        assert_eq!((x.id, x.method.as_str(), x.body.unwrap().text.as_deref()), (3, "POST", Some("hi")));
        assert_eq!(parse_request(r#"{"op":"abort","id":3}"#).unwrap(), GmRequest::Abort { id: 3 });
        assert_eq!(
            parse_request(r#"{"op":"menu","id":"2","caption":"Settings"}"#).unwrap(),
            GmRequest::Menu { id: "2".into(), caption: Some("Settings".into()) }
        );
        assert_eq!(parse_request(r#"{"op":"menu","id":"2","caption":null}"#).unwrap(), GmRequest::Menu { id: "2".into(), caption: None });
        assert!(parse_request(r#"{"op":"format_disk"}"#).is_err());
        assert!(parse_request("not json").is_err());
        assert!(header_allowed("X-Requested-With") && !header_allowed("Cookie") && !header_allowed("sec-fetch-mode"));
        assert_eq!(decode_text(b"caf\xe9", "text/plain; charset=ISO-8859-1"), "café");
        assert_eq!(decode_text("\u{feff}ok".as_bytes(), ""), "ok");
    }

    #[test]
    fn script_assembly() {
        let m = meta::parse("// ==UserScript==\n// @name A </script> b\n// @grant GM_setValue\n// @run-at document-body\n// ==/UserScript==\n").unwrap();
        let mut values = Map::new();
        values.insert("k".into(), Value::String("</script>".into()));
        let resources = HashMap::new();
        let requires = vec!["var lib = 1;".to_string()];
        let b = ScriptBuild {
            meta: &m,
            uuid: "u-1",
            source: "GM_setValue('k', lib);",
            requires: &requires,
            resources: &resources,
            values: &values,
            isolated: true,
            handler: "prismus7",
            guard: Some("location.host === 'a.test'"),
            run_at: m.run_at,
        };
        let js = build_script(&b);
        assert!(js.starts_with("(function () {\nif (!(location.host === 'a.test')) return;"));
        assert!(js.contains(r#"window.webkit.messageHandlers["prismus7"]"#));
        assert!(js.contains(&format!(r#""k":"{}u003c/script>""#, '\\')), "stored values are embedded, escaped");
        assert!(js.contains("var lib = 1;\n;\nGM_setValue('k', lib);"), "requires run first, in the same scope");
        assert!(js.contains("MutationObserver"), "document-body waits for <body>");
        assert!(!js.contains("__VALUES__") && !js.contains("__HANDLER__"));
        assert!(js.trim_end().ends_with("//# sourceURL=prism-userscript/A___script__b.user.js"));

        let page = build_script(&ScriptBuild { isolated: false, ..b });
        assert!(page.contains("var __prismVals = {};"), "the page world never receives stored values");
        assert!(page.contains("if (false)"));
        assert!(injects_at_start(RunAt::DocumentBody) && !injects_at_start(RunAt::DocumentIdle));
    }
}
