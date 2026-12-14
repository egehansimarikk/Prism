//! Layer 2: ad-blocking filter lists compiled into WebKit content blockers.
//!
//! [`convert`] turns an Adblock Plus / uBlock Origin list (or a hosts file)
//! into WebKit's content-blocker JSON (the Safari format). [`FilterStore`]
//! compiles that JSON with `WebKitUserContentFilterStore` (bytecode cached on
//! disk, so a list that did not change loads at startup without
//! recompiling), and [`ContentFilter`] is the compiled result that each tab's
//! `UserContentManager` takes. Content blockers apply to every load,
//! including resources named in the initial HTML, which the injected JS filter
//! could not see.
//!
//! Supported: `||host^`, `|https://` anchors, `*` and `^`, the options
//! `$script,image,stylesheet,font,media,xmlhttprequest,subdocument,ping,
//! websocket,popup,other,document` (and `~` negations), `$third-party` /
//! `$first-party`, `$domain=`, `$match-case`, `@@` exceptions, element hiding
//! (`##sel`, `a.com,~b.com##sel`) and hosts-file / bare-domain lines.
//! Counted as unsupported and skipped: scriptlets, `$redirect`,
//! `$removeparam`, `$csp`, procedural cosmetics, `#@#` and `/regex/` rules.

use serde_json::{Value, json};

/// WebKit rejects bigger rule lists.
pub const MAX_RULES: usize = 150_000;
/// Generic hiding selectors are grouped into one rule each this many.
const SELECTORS_PER_RULE: usize = 100;

/// The result of converting one list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Conversion {
    /// Content-blocker rules, block/hide rules first and exceptions last
    /// (`ignore-previous-rules` only affects earlier rules).
    pub rules: Vec<Value>,
    /// Filter lines that were turned into rules.
    pub converted: usize,
    /// Filter lines that are valid but cannot be expressed in WebKit.
    pub unsupported: usize,
    /// `! Title:` of the list.
    pub title: Option<String>,
    /// `! Expires:` in seconds.
    pub expires: Option<u64>,
}

impl Conversion {
    pub fn json(&self) -> String {
        // An empty list is not valid content-blocker JSON; this rule matches nothing real.
        if self.rules.is_empty() {
            return r#"[{"trigger":{"url-filter":"^prism-empty-list:"},"action":{"type":"block"}}]"#.into();
        }
        Value::Array(self.rules.clone()).to_string()
    }
}

const RESOURCE_TYPES: &[(&str, &[&str])] = &[
    ("script", &["script"]),
    ("image", &["image"]),
    ("stylesheet", &["style-sheet"]),
    ("css", &["style-sheet"]),
    ("font", &["font"]),
    ("media", &["media"]),
    ("xmlhttprequest", &["fetch"]),
    ("xhr", &["fetch"]),
    ("subdocument", &["document"]),
    ("frame", &["document"]),
    ("ping", &["ping"]),
    ("beacon", &["ping"]),
    ("websocket", &["websocket"]),
    ("popup", &["popup"]),
    ("other", &["other"]),
    ("object", &["other"]),
];

/// Every type a rule without type options applies to.
const ALL_TYPES: &[&str] =
    &["document", "image", "style-sheet", "script", "font", "raw", "svg-document", "media", "popup", "ping", "fetch", "websocket", "other"];

/// Options that change what a request rule means in a way WebKit cannot express.
const UNSUPPORTED_OPTIONS: &[&str] = &[
    "redirect",
    "redirect-rule",
    "rewrite",
    "removeparam",
    "queryprune",
    "csp",
    "replace",
    "header",
    "permissions",
    "urltransform",
    "elemhide",
    "ehide",
    "generichide",
    "ghide",
    "specifichide",
    "shide",
    "genericblock",
    "badfilter",
    "inline-script",
    "inline-font",
    "cname",
    "webrtc",
    "empty",
    "mp4",
    "to",
    "denyallow",
    "method",
    "strict1p",
    "strict3p",
    "ipaddress",
];

/// Cosmetic markers WebKit cannot apply (procedural or script-based).
const PROCEDURAL: &[&str] = &[
    ":-abp-",
    ":has-text(",
    ":contains(",
    ":xpath(",
    ":upward(",
    ":matches-css",
    ":matches-path(",
    ":matches-attr(",
    ":min-text-length(",
    ":remove(",
    ":style(",
    ":watch-attr(",
    ":others(",
    ":nth-ancestor(",
    ":if(",
    ":if-not(",
    ":matches-media(",
    ":remove-attr(",
    ":remove-class(",
];

fn is_domain_like(s: &str) -> bool {
    s.contains('.')
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// `! Expires: 4 days (update frequency)` → seconds.
fn parse_expires(value: &str) -> Option<u64> {
    let mut words = value.split_whitespace();
    let n: u64 = words.next()?.parse().ok()?;
    let unit = words.next().unwrap_or("days").to_ascii_lowercase();
    let secs = if unit.starts_with("hour") {
        3600
    } else if unit.starts_with("day") {
        86_400
    } else {
        return None;
    };
    Some((n * secs).clamp(3600, 30 * 86_400))
}

/// ABP pattern (without anchors' prefix handled) → WebKit `url-filter` regex.
/// WebKit's subset: `.` `*` `+` `?` `[]` `()` `^` (at start) `$` (at end); no `|` or `{}`.
fn url_filter(pattern: &str) -> Option<String> {
    let mut p = pattern;
    let mut out = String::new();
    let mut end_anchor = false;
    if let Some(rest) = p.strip_prefix("||") {
        // Scheme, then any subdomains, then the host.
        out.push_str("^[^:]+://+([^:/]+\\.)?");
        p = rest;
    } else if let Some(rest) = p.strip_prefix('|') {
        out.push('^');
        p = rest;
    }
    if let Some(rest) = p.strip_suffix('|') {
        end_anchor = true;
        p = rest;
    }
    let p = p.trim_start_matches('*');
    let p = if end_anchor { p } else { p.trim_end_matches('*') };
    if p.is_empty() && out.is_empty() {
        return None;
    }
    for c in p.chars() {
        match c {
            '*' => out.push_str(".*"),
            // Separator: anything but a letter, digit or one of `_-.%`. A URL
            // that ends right after the host has a `/` there in WebKit.
            '^' => out.push_str("[^a-zA-Z0-9_.%-]"),
            '.' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '\\' | '$' | '|' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            // WebKit only matches ASCII; such rules are rare and would never match.
            _ => return None,
        }
    }
    if end_anchor {
        out.push('$');
    }
    Some(out)
}

/// `pattern$options`: the last `$` followed by an option name (`~name`,
/// then `=`, `,` or the end). A `$` elsewhere belongs to the pattern.
fn split_options(body: &str) -> (&str, Option<&str>) {
    for (i, _) in body.match_indices('$').collect::<Vec<_>>().into_iter().rev() {
        let rest = &body[i + 1..];
        let bare = rest.trim_start_matches('~');
        let name_len = bare.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').count();
        if name_len > 0 && matches!(bare[name_len..].chars().next(), None | Some('=') | Some(',')) {
            return (&body[..i], Some(rest));
        }
    }
    (body, None)
}

#[derive(Default)]
struct Options {
    types: Option<Vec<&'static str>>,
    load_type: Option<&'static str>,
    if_domain: Vec<String>,
    unless_domain: Vec<String>,
    case_sensitive: bool,
    document: bool,
}

/// Parse `$a,b,~c`. `None` = the rule must be skipped as unsupported.
fn parse_options(text: &str) -> Option<Options> {
    let mut o = Options::default();
    let mut include: Vec<&'static str> = Vec::new();
    let mut exclude: Vec<&'static str> = Vec::new();
    for raw in text.split(',') {
        let opt = raw.trim();
        let (negated, name) = match opt.strip_prefix('~') {
            Some(n) => (true, n),
            None => (false, opt),
        };
        let (key, value) = match name.split_once('=') {
            Some((k, v)) => (k.to_ascii_lowercase(), Some(v)),
            None => (name.to_ascii_lowercase(), None),
        };
        match key.as_str() {
            "third-party" | "3p" => o.load_type = Some(if negated { "first-party" } else { "third-party" }),
            "first-party" | "1p" => o.load_type = Some(if negated { "third-party" } else { "first-party" }),
            "domain" | "from" => {
                for d in value?.split('|') {
                    let d = d.trim().to_ascii_lowercase();
                    match d.strip_prefix('~') {
                        Some(n) if is_domain_like(n) => o.unless_domain.push(format!("*{n}")),
                        None if is_domain_like(&d) => o.if_domain.push(format!("*{d}")),
                        // Regex / entity (`example.*`) domains.
                        _ => return None,
                    }
                }
            }
            "match-case" => o.case_sensitive = true,
            "important" | "all" => {}
            "document" | "doc" if !negated => o.document = true,
            k if UNSUPPORTED_OPTIONS.contains(&k) => return None,
            k => {
                let types = RESOURCE_TYPES.iter().find(|(n, _)| *n == k).map(|(_, t)| *t)?;
                if negated { exclude.extend(types) } else { include.extend(types) }
            }
        }
    }
    if !include.is_empty() {
        include.dedup();
        o.types = Some(include);
    } else if !exclude.is_empty() {
        o.types = Some(ALL_TYPES.iter().copied().filter(|t| !exclude.contains(t)).collect());
    }
    Some(o)
}

fn domain_list(list: &str) -> Option<(Vec<String>, Vec<String>)> {
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    for d in list.split(',').map(str::trim).filter(|d| !d.is_empty()) {
        let d = d.to_ascii_lowercase();
        match d.strip_prefix('~') {
            Some(n) if is_domain_like(n) => exclude.push(format!("*{n}")),
            None if is_domain_like(&d) => include.push(format!("*{d}")),
            _ => return None,
        }
    }
    Some((include, exclude))
}

/// WebKit refuses a trigger with both `if-domain` and `unless-domain`: the
/// narrower `if-domain` is kept.
fn set_domains(trigger: &mut serde_json::Map<String, Value>, include: Vec<String>, exclude: Vec<String>) {
    if !include.is_empty() {
        trigger.insert("if-domain".into(), json!(include));
    } else if !exclude.is_empty() {
        trigger.insert("unless-domain".into(), json!(exclude));
    }
}

/// Convert one list. Comments and blank lines are not counted.
pub fn convert(text: &str) -> Conversion {
    let mut out = Conversion::default();
    let mut blocks: Vec<Value> = Vec::new();
    let mut hides: Vec<Value> = Vec::new();
    let mut generic: Vec<String> = Vec::new();
    let mut exceptions: Vec<Value> = Vec::new();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        if let Some(comment) = line.strip_prefix('!') {
            let comment = comment.trim();
            if let Some(t) = comment.strip_prefix("Title:") {
                out.title = Some(t.trim().to_string());
            } else if let Some(e) = comment.strip_prefix("Expires:") {
                out.expires = parse_expires(e.trim());
            }
            continue;
        }

        // Cosmetic filters: `domains##selector` and the variants WebKit lacks.
        if let Some(pos) = line.find('#') {
            let rest = &line[pos..];
            if rest.starts_with("##")
                || rest.starts_with("#@#")
                || rest.starts_with("#?#")
                || rest.starts_with("#$#")
                || rest.starts_with("#%#")
                || rest.starts_with("#@")
            {
                let domains = &line[..pos];
                let Some(selector) = rest.strip_prefix("##").map(str::trim) else {
                    out.unsupported += 1;
                    continue;
                };
                if selector.is_empty()
                    || selector.starts_with('+')
                    || selector.starts_with('^')
                    || PROCEDURAL.iter().any(|p| selector.contains(p))
                {
                    out.unsupported += 1;
                    continue;
                }
                let Some((include, exclude)) = domain_list(domains) else {
                    out.unsupported += 1;
                    continue;
                };
                out.converted += 1;
                if include.is_empty() && exclude.is_empty() {
                    generic.push(selector.to_string());
                } else {
                    let mut trigger = serde_json::Map::new();
                    trigger.insert("url-filter".into(), json!(".*"));
                    set_domains(&mut trigger, include, exclude);
                    hides.push(json!({ "trigger": trigger, "action": { "type": "css-display-none", "selector": selector } }));
                }
                continue;
            }
            if pos == 0 {
                // A hosts-file comment.
                continue;
            }
        }

        // Hosts-file line (`0.0.0.0 host`) or a bare domain.
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or_default();
        let host_line = if matches!(first, "0.0.0.0" | "127.0.0.1" | "::" | "::1" | "::0") {
            match words.next() {
                Some(h) if is_domain_like(h) && h != "localhost" && h != "localhost.localdomain" => Some(h.to_ascii_lowercase()),
                _ => continue,
            }
        } else if is_domain_like(line) {
            Some(line.to_ascii_lowercase())
        } else {
            None
        };
        let owned;
        let line = match host_line {
            Some(h) => {
                owned = format!("||{h}^");
                owned.as_str()
            }
            None => line,
        };

        // Network rule.
        let (exception, body) = match line.strip_prefix("@@") {
            Some(b) => (true, b),
            None => (false, line),
        };
        if body.starts_with('/') && body.len() > 1 && body[1..].split('$').next().is_some_and(|p| p.ends_with('/')) {
            out.unsupported += 1;
            continue;
        }
        let (pattern, options) = split_options(body);
        let Some(opts) = options.map(parse_options).unwrap_or_else(|| Some(Options::default())) else {
            out.unsupported += 1;
            continue;
        };
        let filter = if opts.document && exception && (pattern.is_empty() || pattern == "*") {
            None
        } else {
            match url_filter(pattern) {
                Some(f) => Some(f),
                None if pattern.is_empty() || pattern == "*" => Some(".*".to_string()),
                None => {
                    out.unsupported += 1;
                    continue;
                }
            }
        };
        let mut trigger = serde_json::Map::new();
        if exception && opts.document {
            // `@@||site^$document`: the whole site is exempt from this list.
            let host = pattern.trim_start_matches("||").trim_end_matches('^').trim_end_matches('/');
            if is_domain_like(host) {
                trigger.insert("url-filter".into(), json!(".*"));
                trigger.insert("if-domain".into(), json!([format!("*{}", host.to_ascii_lowercase())]));
            } else if !opts.if_domain.is_empty() {
                trigger.insert("url-filter".into(), json!(".*"));
                trigger.insert("if-domain".into(), json!(opts.if_domain));
            } else {
                out.unsupported += 1;
                continue;
            }
        } else {
            trigger.insert("url-filter".into(), json!(filter.unwrap_or_else(|| ".*".into())));
            if opts.case_sensitive {
                trigger.insert("url-filter-is-case-sensitive".into(), json!(true));
            }
            if let Some(types) = &opts.types {
                trigger.insert("resource-type".into(), json!(types));
            } else if opts.document && !exception {
                trigger.insert("resource-type".into(), json!(["document"]));
            }
            if let Some(load) = opts.load_type {
                trigger.insert("load-type".into(), json!([load]));
            }
            set_domains(&mut trigger, opts.if_domain, opts.unless_domain);
        }
        out.converted += 1;
        let action = if exception { "ignore-previous-rules" } else { "block" };
        let rule = json!({ "trigger": trigger, "action": { "type": action } });
        if exception { exceptions.push(rule) } else { blocks.push(rule) }
    }

    for chunk in generic.chunks(SELECTORS_PER_RULE) {
        hides.push(json!({ "trigger": { "url-filter": ".*" }, "action": { "type": "css-display-none", "selector": chunk.join(", ") } }));
    }
    let mut rules = blocks;
    rules.append(&mut hides);
    rules.append(&mut exceptions);
    if rules.len() > MAX_RULES {
        // Keep the exceptions (at the end): drop block rules from the middle.
        let excess = rules.len() - MAX_RULES;
        out.unsupported += excess;
        out.converted = out.converted.saturating_sub(excess);
        let keep_tail = rules.split_off(rules.len() - out_exceptions_len(&rules));
        rules.truncate(MAX_RULES - keep_tail.len());
        rules.extend(keep_tail);
    }
    out.rules = rules;
    out
}

fn out_exceptions_len(rules: &[Value]) -> usize {
    rules.iter().rev().take_while(|r| r["action"]["type"] == "ignore-previous-rules").count()
}

/// The built-in list: Prism's former JS filter, as filter text.
pub fn builtin_list(hosts: &[&str], hide_css_selectors: &str) -> String {
    let mut text = String::from("! Title: Prism built-in\n");
    for h in hosts {
        text.push_str(&format!("||{h}^\n"));
    }
    for sel in hide_css_selectors.split(',') {
        text.push_str(&format!("##{}\n", sel.trim()));
    }
    text
}

// ---------------------------------------------------------------------------
// WebKit filter store (FFI: webkit2gtk 2.0.2 does not wrap it)
// ---------------------------------------------------------------------------

mod ffi_store {
    use std::ffi::{CStr, CString, c_void};
    use std::path::Path;

    use glib::translate::ToGlibPtr;
    use gtk::gio::ffi as gio;
    use gtk::glib;
    use gtk::glib::ffi as gffi;
    use gtk::glib::gobject_ffi;
    use webkit2gtk::UserContentManager;
    use webkit2gtk::ffi as wk;

    /// A compiled content blocker (refcounted WebKit boxed type).
    pub struct ContentFilter(*mut wk::WebKitUserContentFilter);

    impl ContentFilter {
        pub fn identifier(&self) -> String {
            // SAFETY: the filter is alive while we hold a reference.
            unsafe {
                let p = wk::webkit_user_content_filter_get_identifier(self.0);
                if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
            }
        }

        pub fn add_to(&self, manager: &UserContentManager) {
            // SAFETY: both objects are alive; the manager takes its own reference.
            unsafe { wk::webkit_user_content_manager_add_filter(manager.to_glib_none().0, self.0) }
        }
    }

    pub fn remove_from(manager: &UserContentManager, identifier: &str) {
        let Ok(id) = CString::new(identifier) else {
            return;
        };
        // SAFETY: valid manager and NUL-terminated id.
        unsafe { wk::webkit_user_content_manager_remove_filter_by_id(manager.to_glib_none().0, id.as_ptr()) }
    }

    impl Clone for ContentFilter {
        fn clone(&self) -> Self {
            // SAFETY: adds a reference to a live filter.
            Self(unsafe { wk::webkit_user_content_filter_ref(self.0) })
        }
    }

    impl Drop for ContentFilter {
        fn drop(&mut self) {
            // SAFETY: we own one reference.
            unsafe { wk::webkit_user_content_filter_unref(self.0) }
        }
    }

    impl std::fmt::Debug for ContentFilter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "ContentFilter({})", self.identifier())
        }
    }

    /// `WebKitUserContentFilterStore`: compiled filters cached in a directory.
    pub struct FilterStore(*mut wk::WebKitUserContentFilterStore);

    impl Drop for FilterStore {
        fn drop(&mut self) {
            // SAFETY: we own the reference returned by `_new`.
            unsafe { gobject_ffi::g_object_unref(self.0 as *mut gobject_ffi::GObject) }
        }
    }

    type Done = Box<dyn FnOnce(Result<ContentFilter, String>)>;

    struct Pending {
        store: *mut wk::WebKitUserContentFilterStore,
        done: Done,
        load: bool,
    }

    unsafe extern "C" fn finished(_source: *mut gobject_ffi::GObject, result: *mut gio::GAsyncResult, data: *mut c_void) {
        // SAFETY: `data` is the `Pending` boxed in `start`; it is consumed once.
        let pending = unsafe { Box::from_raw(data as *mut Pending) };
        let mut error: *mut gffi::GError = std::ptr::null_mut();
        let filter = unsafe {
            if pending.load {
                wk::webkit_user_content_filter_store_load_finish(pending.store, result, &mut error)
            } else {
                wk::webkit_user_content_filter_store_save_finish(pending.store, result, &mut error)
            }
        };
        let outcome = if filter.is_null() {
            let message = if error.is_null() {
                "unknown error".to_string()
            } else {
                // SAFETY: a GError set by the finish call; freed right after.
                let m = unsafe { CStr::from_ptr((*error).message).to_string_lossy().into_owned() };
                unsafe { gffi::g_error_free(error) };
                m
            };
            Err(message)
        } else {
            Ok(ContentFilter(filter))
        };
        // SAFETY: balances the reference taken in `start`.
        unsafe { gobject_ffi::g_object_unref(pending.store as *mut gobject_ffi::GObject) };
        (pending.done)(outcome);
    }

    impl FilterStore {
        pub fn new(dir: &Path) -> Option<Self> {
            let _ = std::fs::create_dir_all(dir);
            let path = CString::new(dir.to_string_lossy().as_bytes()).ok()?;
            // SAFETY: valid NUL-terminated path; returns a new reference.
            let store = unsafe { wk::webkit_user_content_filter_store_new(path.as_ptr()) };
            (!store.is_null()).then_some(Self(store))
        }

        fn pending(&self, done: Done, load: bool) -> *mut c_void {
            // SAFETY: keep the store alive until the callback runs.
            unsafe { gobject_ffi::g_object_ref(self.0 as *mut gobject_ffi::GObject) };
            Box::into_raw(Box::new(Pending { store: self.0, done, load })) as *mut c_void
        }

        /// Compile `json` as `identifier` (asynchronous; `done` runs on the GTK thread).
        pub fn save(&self, identifier: &str, json: String, done: impl FnOnce(Result<ContentFilter, String>) + 'static) {
            let Ok(id) = CString::new(identifier) else {
                return done(Err("invalid identifier".into()));
            };
            let bytes = glib::Bytes::from_owned(json.into_bytes());
            let data = self.pending(Box::new(done), false);
            // SAFETY: all pointers are valid for the call; WebKit refs the bytes.
            unsafe {
                wk::webkit_user_content_filter_store_save(
                    self.0,
                    id.as_ptr(),
                    bytes.to_glib_none().0,
                    std::ptr::null_mut(),
                    Some(finished),
                    data,
                )
            }
        }

        /// Load the cached bytecode of `identifier`.
        pub fn load(&self, identifier: &str, done: impl FnOnce(Result<ContentFilter, String>) + 'static) {
            let Ok(id) = CString::new(identifier) else {
                return done(Err("invalid identifier".into()));
            };
            let data = self.pending(Box::new(done), true);
            // SAFETY: valid pointers.
            unsafe { wk::webkit_user_content_filter_store_load(self.0, id.as_ptr(), std::ptr::null_mut(), Some(finished), data) }
        }

        /// Delete the cached bytecode of `identifier` (fire and forget).
        pub fn remove(&self, identifier: &str) {
            unsafe extern "C" fn removed(source: *mut gobject_ffi::GObject, result: *mut gio::GAsyncResult, _: *mut c_void) {
                let mut error: *mut gffi::GError = std::ptr::null_mut();
                // SAFETY: the source is the store the call was made on.
                unsafe {
                    wk::webkit_user_content_filter_store_remove_finish(source as *mut wk::WebKitUserContentFilterStore, result, &mut error);
                    if !error.is_null() {
                        gffi::g_error_free(error);
                    }
                }
            }
            let Ok(id) = CString::new(identifier) else {
                return;
            };
            // SAFETY: valid pointers; the GTask keeps the source object alive.
            unsafe {
                wk::webkit_user_content_filter_store_remove(self.0, id.as_ptr(), std::ptr::null_mut(), Some(removed), std::ptr::null_mut())
            }
        }
    }
}

pub use ffi_store::{ContentFilter, FilterStore, remove_from};

#[cfg(test)]
mod tests {
    use super::*;

    fn one(line: &str) -> Value {
        let c = convert(line);
        assert_eq!(c.rules.len(), 1, "{line}: {:?}", c.rules);
        c.rules[0].clone()
    }

    fn matches(filter: &str, url: &str) -> bool {
        regex::Regex::new(filter).unwrap().is_match(url)
    }

    #[test]
    fn network_rules() {
        let r = one("||ads.example.com^");
        let f = r["trigger"]["url-filter"].as_str().unwrap();
        assert!(matches(f, "https://ads.example.com/x.js"));
        assert!(matches(f, "https://cdn.ads.example.com/"));
        assert!(!matches(f, "https://notads.example.com/"));
        assert!(!matches(f, "https://ads.example.community/"));
        assert_eq!(r["action"]["type"], "block");

        let r = one("|https://track.test/pixel.gif|");
        assert_eq!(r["trigger"]["url-filter"], "^https://track\\.test/pixel\\.gif$");

        let r = one("/banner/*/ad_$image,third-party,domain=a.com|~b.com");
        assert_eq!(r["trigger"]["url-filter"], "/banner/.*/ad_");
        assert_eq!(r["trigger"]["resource-type"], json!(["image"]));
        assert_eq!(r["trigger"]["load-type"], json!(["third-party"]));
        assert_eq!(r["trigger"]["if-domain"], json!(["*a.com"]));
        assert!(r["trigger"].get("unless-domain").is_none(), "WebKit forbids both");

        let r = one("||x.test^$~script,~image");
        let types = r["trigger"]["resource-type"].as_array().unwrap();
        assert!(!types.contains(&json!("script")) && types.contains(&json!("fetch")));

        let r = one("||cdn.test^$xmlhttprequest,match-case,~third-party");
        assert_eq!(r["trigger"]["resource-type"], json!(["fetch"]));
        assert_eq!(r["trigger"]["load-type"], json!(["first-party"]));
        assert_eq!(r["trigger"]["url-filter-is-case-sensitive"], true);
    }

    #[test]
    fn hosts_and_domains() {
        let c = convert("# hosts\n127.0.0.1 localhost\n0.0.0.0 tracker.test\n0.0.0.0 bad.test # trailing\nplain.example\n");
        assert_eq!(c.converted, 3);
        assert!(matches(c.rules[0]["trigger"]["url-filter"].as_str().unwrap(), "http://tracker.test/a"));
        assert!(matches(c.rules[2]["trigger"]["url-filter"].as_str().unwrap(), "https://www.plain.example/"));
    }

    #[test]
    fn cosmetics_and_order() {
        let text = "! Title: Test list\n! Expires: 4 days (update frequency)\n@@||good.test^\n##.ad-banner\n##div[id^=\"ad-\"]\n\
                    example.com,~shop.example.com##.sidebar-ad\n~news.test##.promo\n||bad.test^\n";
        let c = convert(text);
        assert_eq!(c.title.as_deref(), Some("Test list"));
        assert_eq!(c.expires, Some(4 * 86_400));
        assert_eq!(c.converted, 6);
        let kinds: Vec<&str> = c.rules.iter().map(|r| r["action"]["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["block", "css-display-none", "css-display-none", "css-display-none", "ignore-previous-rules"]);
        assert_eq!(c.rules[1]["trigger"]["if-domain"], json!(["*example.com"]));
        assert_eq!(c.rules[2]["trigger"]["unless-domain"], json!(["*news.test"]));
        assert_eq!(c.rules[3]["action"]["selector"], ".ad-banner, div[id^=\"ad-\"]");
    }

    #[test]
    fn unsupported_is_counted() {
        let text = "||x.test^$redirect=noop.js\nexample.com##+js(abort-on-property-read, x)\nexample.com#@#.ad\n\
                    example.com#?#div:has-text(Sponsored)\n##.x:-abp-has(.y)\n/^https?:\\/\\/[a-z]+\\.ads\\./\n||y.test^$csp=script-src 'none'\n\
                    ||z.test^$removeparam=utm_source\n||w.test^$unknownoption\n";
        let c = convert(text);
        assert_eq!((c.converted, c.unsupported), (0, 9), "{:?}", c.rules);
        assert!(c.json().starts_with('['), "an empty list still compiles");
    }

    #[test]
    fn document_exceptions() {
        let r = one("@@||paused.test^$document");
        assert_eq!(r["trigger"]["if-domain"], json!(["*paused.test"]));
        assert_eq!(r["action"]["type"], "ignore-previous-rules");
    }

    #[test]
    fn builtin() {
        let c = convert(&builtin_list(&["doubleclick.net", "criteo.com"], "ins.adsbygoogle, .ad-slot"));
        assert_eq!(c.converted, 4);
        assert_eq!(c.title.as_deref(), Some("Prism built-in"));
    }
}
