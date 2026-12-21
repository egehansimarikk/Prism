//! What the user typed → an address or a search.

use std::net::IpAddr;

/// Schemes that are opened as typed. `javascript:` is missing on purpose:
/// pasted scripts are a classic way to steal accounts.
const SCHEMES: [&str; 9] =
    ["http://", "https://", "file://", "about:", "data:", "view-source:", "prism://", "chrome-extension://", "blob:"];

pub enum Target {
    Url(String),
    Search(String),
}

fn is_local(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|ip| match ip {
            IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
            IpAddr::V6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
        })
}

/// Host part of `host[:port][/path]`, if it looks like an address and not like words.
fn typed_host(text: &str) -> Option<String> {
    if text.chars().any(char::is_whitespace) || text.contains('@') && !text.contains('/') {
        return None;
    }
    let authority = text.split(['/', '?', '#']).next()?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => {
            let (inner, after) = rest.split_once(']')?;
            inner.parse::<std::net::Ipv6Addr>().ok()?;
            (format!("[{inner}]"), after.strip_prefix(':'))
        }
        None => match authority.split_once(':') {
            Some((host, port)) => (host.to_ascii_lowercase(), Some(port)),
            None => (authority.to_ascii_lowercase(), None),
        },
    };
    if port.is_some_and(|p| p.parse::<u16>().is_err()) {
        return None;
    }
    if host.starts_with('[') || host == "localhost" || host.parse::<std::net::Ipv4Addr>().is_ok() {
        return Some(host);
    }
    // "3.14" and "1.2.3" are numbers, not hosts.
    let top = host.trim_end_matches('.').rsplit('.').next().unwrap_or_default();
    let dotted = host.contains('.') && !host.starts_with('.') && !host.contains("..");
    let named = top.chars().count() >= 2 && !top.chars().all(|c| c.is_ascii_digit());
    if (dotted && named || port.is_some() && !host.is_empty()) && url::Url::parse(&format!("http://{host}/")).is_ok() {
        return Some(host);
    }
    None
}

pub fn parse(input: &str) -> Option<Target> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if SCHEMES.iter().any(|s| lower.starts_with(s)) {
        // "about:blank" is an address, "about: cats" is not.
        if !text.contains(' ') || !lower.starts_with("about:") {
            return Some(Target::Url(text.to_string()));
        }
    }
    if text.starts_with('/') && std::path::Path::new(text).exists() {
        return url::Url::from_file_path(text).ok().map(|u| Target::Url(u.into()));
    }
    Some(match typed_host(text) {
        Some(host) => Target::Url(format!("{}://{text}", if is_local(&host) { "http" } else { "https" })),
        None => Target::Search(text.to_string()),
    })
}

/// The address to load for `input`; `template` is the search engine's (`%s` = query).
pub fn resolve(input: &str, template: &str) -> Option<String> {
    Some(match parse(input)? {
        Target::Url(url) => url,
        Target::Search(query) => {
            let query: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
            template.replace("%s", &query)
        }
    })
}

/// The address as shown in the address bar.
/// The address a tab is about: the warning page stands in for the site whose certificate was refused.
pub fn shown(url: &str) -> std::borrow::Cow<'_, str> {
    match crate::cef_engine::certs::parse_page_address(url) {
        Some((_, original)) if !original.is_empty() => original.into(),
        _ => url.into(),
    }
}

pub fn display(url: &str) -> String {
    let url = &*shown(url);
    match url {
        "about:blank" | "prism://newtab/" | "prism://newtab" => String::new(),
        _ => url.strip_prefix("prism://").map_or_else(|| url.to_string(), |rest| format!("prism://{}", rest.trim_end_matches('/'))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go(input: &str) -> String {
        resolve(input, "https://s.test/?q=%s").unwrap_or_default()
    }

    #[test]
    fn the_warning_page_shows_the_refused_address() {
        let page = crate::cef_engine::certs::page_address(3, "https://bad.test/x?y=1");
        assert_eq!(display(&page), "https://bad.test/x?y=1");
        assert_eq!(&*shown(&page), "https://bad.test/x?y=1");
        assert_eq!(display("prism://certerror/"), "prism://certerror");
        assert_eq!(&*shown("https://ok.test/"), "https://ok.test/");
    }

    #[test]
    fn addresses_are_recognised() {
        assert_eq!(go("example.com"), "https://example.com");
        assert_eq!(go(" example.com/a b".trim()), "https://s.test/?q=example.com%2Fa+b");
        assert_eq!(go("münchen.de"), "https://münchen.de");
        assert_eq!(go("localhost:3000/x"), "http://localhost:3000/x");
        assert_eq!(go("192.168.1.1"), "http://192.168.1.1");
        assert_eq!(go("8.8.8.8"), "https://8.8.8.8");
        assert_eq!(go("[::1]:8080"), "http://[::1]:8080");
        assert_eq!(go("nas:5000"), "https://nas:5000");
        assert_eq!(go("prism://settings"), "prism://settings");
        assert_eq!(go("view-source:https://a.test"), "view-source:https://a.test");
        assert!(resolve("  ", "x").is_none());
    }

    #[test]
    fn words_are_searched() {
        for (input, query) in [
            ("rust slint", "rust+slint"),
            ("3.14", "3.14"),
            ("what is 1.2.3", "what+is+1.2.3"),
            ("javascript:alert(1)", "javascript%3Aalert%281%29"),
            ("me@example.com", "me%40example.com"),
            ("c++", "c%2B%2B"),
            ("note: buy milk", "note%3A+buy+milk"),
            ("hello...", "hello..."),
        ] {
            assert_eq!(go(input), format!("https://s.test/?q={query}"), "{input}");
        }
    }

    #[test]
    fn internal_addresses_are_shown_short() {
        assert_eq!(display("prism://newtab/"), "");
        assert_eq!(display("prism://settings/"), "prism://settings");
        assert_eq!(display("https://a.test/"), "https://a.test/");
    }
}
