//! The `prism://` scheme: built-in pages and their JSON API.
//!
//! A page at `prism://settings/` talks to `prism://settings/api/<call>`, so
//! everything is same-origin. Three things keep web pages out: the scheme is
//! display-isolated (the web cannot link to or embed it), API calls must come
//! from a `prism://` frame, and they must carry a token that only the served
//! pages contain. The one call open to others is `prism://bridge/`, which
//! answers installed extensions only (see `extensions::bridge`).

use std::sync::{Arc, Mutex};

use cef::*;
use serde_json::Value;

use super::view::lock;
use super::text;
use crate::services;

pub const SCHEME: &str = "prism";

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; \
                   connect-src 'self'; font-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[derive(Debug, Clone, Default)]
pub struct Response {
    pub status: i32,
    pub mime: &'static str,
    pub body: Vec<u8>,
    /// `Access-Control-Allow-Origin` for the extension bridge.
    pub allow_origin: Option<String>,
}

impl Response {
    pub fn new(mime: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self { status: 200, mime, body: body.into(), allow_origin: None }
    }

    pub fn error(status: i32, message: &str) -> Self {
        Self { status, ..Self::json(&serde_json::json!({ "error": message })) }
    }

    pub fn json(value: &Value) -> Self {
        Self::new("application/json", value.to_string())
    }
}

/// `(host, path)` of a prism:// address, query and fragment removed.
pub fn split(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("prism://")?;
    let rest = rest.split(['?', '#']).next()?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    Some((host.to_ascii_lowercase(), path.to_string()))
}

pub fn query(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next()?;
    url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

struct Transfer {
    response: Option<Response>,
    offset: usize,
}

wrap_resource_handler! {
    struct Handler {
        state: Arc<Mutex<Transfer>>,
        job: Arc<Mutex<Option<Job>>>,
    }

    impl ResourceHandler {
        fn open(&self, _request: Option<&mut Request>, handle_request: Option<&mut i32>, callback: Option<&mut Callback>) -> i32 {
            let Some(handle) = handle_request else { return 0 };
            match (lock(&self.job).take(), callback) {
                (Some(job), Some(callback)) => {
                    *handle = 0;
                    let (state, callback) = (self.state.clone(), callback.clone());
                    services::get().runtime.spawn_blocking(move || {
                        let response = job();
                        lock(&state).response = Some(response);
                        callback.cont();
                    });
                }
                _ => *handle = 1,
            }
            1
        }

        fn response_headers(&self, response: Option<&mut cef::Response>, response_length: Option<&mut i64>, _redirect: Option<&mut CefString>) {
            let state = lock(&self.state);
            let (Some(out), Some(ours)) = (response, state.response.as_ref()) else { return };
            out.set_status(ours.status);
            out.set_mime_type(Some(&ours.mime.into()));
            out.set_charset(Some(&"utf-8".into()));
            let header = |name: &str, value: &str| out.set_header_by_name(Some(&name.into()), Some(&value.into()), 1);
            header("Cache-Control", "no-store");
            header("X-Content-Type-Options", "nosniff");
            if ours.mime == "text/html" {
                header("Content-Security-Policy", CSP);
            }
            if let Some(origin) = &ours.allow_origin {
                header("Access-Control-Allow-Origin", origin);
            }
            if let Some(length) = response_length {
                *length = ours.body.len() as i64;
            }
        }

        fn read(
            &self, data_out: *mut u8, bytes_to_read: i32, bytes_read: Option<&mut i32>, _callback: Option<&mut ResourceReadCallback>,
        ) -> i32 {
            let Some(read) = bytes_read else { return 0 };
            *read = 0;
            let mut state = lock(&self.state);
            let offset = state.offset;
            let Some(body) = state.response.as_ref().map(|r| &r.body[offset.min(r.body.len())..]) else { return 0 };
            let count = body.len().min(usize::try_from(bytes_to_read).unwrap_or(0));
            if count == 0 || data_out.is_null() {
                return 0;
            }
            // SAFETY: CEF provides at least `bytes_to_read` writable bytes.
            unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), data_out, count) };
            state.offset += count;
            *read = count as i32;
            1
        }
    }
}

type Job = Box<dyn FnOnce() -> Response + Send>;

fn respond(response: Response) -> ResourceHandler {
    Handler::new(Arc::new(Mutex::new(Transfer { response: Some(response), offset: 0 })), Arc::default())
}

fn respond_later(job: impl FnOnce() -> Response + Send + 'static) -> ResourceHandler {
    Handler::new(
        Arc::new(Mutex::new(Transfer { response: None, offset: 0 })),
        Arc::new(Mutex::new(Some(Box::new(job) as Job))),
    )
}

/// The request body, up to 32 MiB.
fn post_body(request: &Request) -> Vec<u8> {
    const LIMIT: usize = 32 << 20;
    let Some(data) = request.post_data() else { return Vec::new() };
    let mut elements = vec![None; data.element_count()];
    data.elements(Some(&mut elements));
    let mut out = Vec::new();
    for element in elements.into_iter().flatten() {
        let length = element.bytes_count().min(LIMIT.saturating_sub(out.len()));
        if length > 0 {
            let start = out.len();
            out.resize(start + length, 0);
            let copied = element.bytes(length, out[start..].as_mut_ptr());
            out.truncate(start + copied.min(length));
        }
    }
    out
}

/// Whether an API call may be answered. The token is the credential: it is random per
/// process and only appears in the pages this scheme serves, so a web page cannot know it.
/// The frame's address is a second check, but CEF reports it as empty until the
/// navigation commits, and a page's first `fetch` can run before that. Empty is
/// therefore accepted; any other address must be a `prism://` page.
fn trusted_caller(frame_url: Option<&str>, sent_token: &str, token: &str) -> bool {
    let frame_ok = frame_url.is_none_or(|url| url.is_empty() || url.starts_with("prism://"));
    frame_ok && !token.is_empty() && sent_token == token
}

wrap_scheme_handler_factory! {
    struct Factory;

    impl SchemeHandlerFactory {
        // CEF's IO thread.
        fn create(
            &self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, _scheme_name: Option<&CefString>, request: Option<&mut Request>,
        ) -> Option<ResourceHandler> {
            let request = request?;
            let url = text(request.url());
            let (host, path) = split(&url)?;
            let header = |name: &str| text(request.header_by_name(Some(&name.into())));
            if host == "bridge" {
                let (origin, body) = (header("Origin"), post_body(request));
                return Some(respond_later(move || crate::extensions::bridge::answer(&origin, &path, &body)));
            }
            if let Some(call) = path.strip_prefix("api/") {
                let frame_url = frame.map(|f| text(f.url()));
                let trusted = trusted_caller(frame_url.as_deref(), &header("X-Prism-Token"), &services::get().token);
                if !trusted {
                    return Some(respond(Response::error(403, "not allowed")));
                }
                let (call, body) = (call.to_string(), post_body(request));
                return Some(respond_later(move || crate::app::api::answer(&call, &body)));
            }
            Some(respond_later(move || crate::app::internal::page(&host, &path, &url)))
        }
    }
}

pub fn register() {
    if register_scheme_handler_factory(Some(&SCHEME.into()), None, Some(&mut Factory::new())) != 1 {
        eprintln!("prism: the prism:// pages could not be registered");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_callers_need_the_token_and_no_foreign_frame() {
        assert!(trusted_caller(Some("prism://newtab/"), "abc", "abc"));
        assert!(trusted_caller(Some(""), "abc", "abc"), "the frame address is empty before commit");
        assert!(trusted_caller(None, "abc", "abc"));
        assert!(!trusted_caller(Some("https://evil.test/"), "abc", "abc"));
        assert!(!trusted_caller(Some("prism://newtab/"), "", "abc"));
        assert!(!trusted_caller(Some("prism://newtab/"), "abd", "abc"));
        assert!(!trusted_caller(Some("prism://newtab/"), "", ""));
    }

    #[test]
    fn prism_addresses_are_split() {
        assert_eq!(split("prism://Settings/api/save?x=1#y"), Some(("settings".into(), "api/save".into())));
        assert_eq!(split("prism://newtab"), Some(("newtab".into(), String::new())));
        assert_eq!(split("https://prism/"), None);
        assert_eq!(query("prism://reader/?id=a%20b&x=2#f", "id").as_deref(), Some("a b"));
        assert_eq!(query("prism://reader/", "id"), None);
    }
}
