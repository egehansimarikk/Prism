//! The cookies Chromium would send to an address, for transfers Prism makes itself.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cef::*;
use tokio::sync::oneshot;

/// Filled by CEF, one cookie at a time. It reports when CEF lets go of the
/// visitor, which is the only sign there is when there are no cookies.
struct Collected {
    pairs: Mutex<Vec<String>>,
    done: Mutex<Option<oneshot::Sender<String>>>,
}

impl Drop for Collected {
    fn drop(&mut self) {
        let pairs = std::mem::take(self.pairs.get_mut().unwrap_or_else(|e| e.into_inner()));
        if let Some(done) = self.done.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = done.send(pairs.join("; "));
        }
    }
}

wrap_cookie_visitor! {
    struct Visitor {
        collected: Arc<Collected>,
    }

    impl CookieVisitor {
        fn visit(&self, cookie: Option<&Cookie>, _count: i32, _total: i32, _delete: Option<&mut i32>) -> i32 {
            if let Some(cookie) = cookie {
                let (name, value) = (cookie.name.to_string(), cookie.value.to_string());
                let pair = if name.is_empty() { value } else { format!("{name}={value}") };
                self.collected.pairs.lock().unwrap_or_else(|e| e.into_inner()).push(pair);
            }
            1
        }
    }
}

fn visit(url: &str, done: oneshot::Sender<String>) {
    let Some(manager) = cookie_manager_get_global_manager(None) else { return };
    let collected = Arc::new(Collected { pairs: Mutex::default(), done: Mutex::new(Some(done)) });
    let mut visitor = Visitor::new(collected);
    manager.visit_url_cookies(Some(&url.into()), 1, Some(&mut visitor));
}

/// The `Cookie` header for `url`, `HttpOnly` cookies included.
pub async fn header_for(url: &str) -> Option<String> {
    let (done, answer) = oneshot::channel();
    visit(url, done);
    let header = tokio::time::timeout(Duration::from_secs(2), answer).await.ok()?.ok()?;
    Some(header).filter(|h| !h.is_empty())
}
