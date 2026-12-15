//! Where a userscript runs: `@match` / `@include` / `@exclude` /
//! `@exclude-match` and the user's additions, compiled to a JS expression the
//! injected script evaluates against `location.href` before doing anything.
//! Without an explicit pattern only `http` and `https` pages match, so
//! `about:`, `data:` and Prism's own pages are never touched.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
struct MatchPattern {
    /// `http`, `https`, `file`, or `*` (http and https).
    scheme: String,
    /// `*`, `*.example.com`, `example.com` (empty for `file`).
    host: String,
    /// Starts with `/`; `*` is a wildcard.
    path: String,
}

impl MatchPattern {
    fn parse(p: &str) -> Option<Self> {
        let p = p.trim();
        if p == "<all_urls>" {
            return Some(Self { scheme: "*".into(), host: "*".into(), path: "/*".into() });
        }
        let (scheme, rest) = p.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "*" | "http" | "https" | "file") {
            return None;
        }
        if scheme == "file" {
            let path = if rest.starts_with('/') { rest.to_string() } else { format!("/{rest}") };
            return Some(Self { scheme, host: String::new(), path });
        }
        let (host, path) = match rest.find('/') {
            Some(at) => (&rest[..at], &rest[at..]),
            // Tampermonkey accepts `*://example.com` as "any path".
            None => (rest, "/*"),
        };
        let host = host.to_ascii_lowercase();
        // A port is not part of a match pattern; ignore it like Chrome does.
        let host = host.split(':').next().unwrap_or_default().to_string();
        let bare = host.strip_prefix("*.").unwrap_or(&host);
        if host.is_empty() || (host != "*" && bare.contains('*')) {
            return None;
        }
        Some(Self { scheme, host, path: path.to_string() })
    }

    fn regex(&self) -> String {
        let scheme = if self.scheme == "*" { "https?".to_string() } else { regex::escape(&self.scheme) };
        let host = if self.scheme == "file" {
            String::new()
        } else if self.host == "*" {
            "[^/]*".to_string()
        } else if let Some(domain) = self.host.strip_prefix("*.") {
            format!("(?:[^/]*\\.)?{}(?::\\d+)?", regex::escape(domain))
        } else {
            format!("{}(?::\\d+)?", regex::escape(&self.host))
        };
        format!("^{scheme}://{host}{}$", wildcard(&self.path))
    }
}

/// Escape for a regex, with `*` as "anything".
fn wildcard(text: &str) -> String {
    text.split('*').map(regex::escape).collect::<Vec<_>>().join(".*")
}

/// Greasemonkey `@include` glob (`*` anywhere, `.tld` = any top-level domain) → regex.
fn glob_regex(glob: &str) -> String {
    let parts: Vec<String> = glob.split(".tld").map(wildcard).collect();
    format!("^{}$", parts.join("\\.(?:[a-z]{2,}|[a-z]{2,3}\\.[a-z]{2})"))
}

/// `/source/flags` → (source, flags).
fn regex_literal(text: &str) -> Option<(String, String)> {
    let t = text.trim();
    if !t.starts_with('/') || t.len() < 2 {
        return None;
    }
    let end = t.rfind('/')?;
    if end == 0 {
        return None;
    }
    let flags = &t[end + 1..];
    flags.chars().all(|c| "gimsuy".contains(c)).then(|| (t[1..end].to_string(), flags.replace('g', "")))
}

/// A JS/Rust regular expression for a match pattern.
pub fn pattern_regex(pattern: &str) -> Option<String> {
    MatchPattern::parse(pattern).map(|p| p.regex())
}

/// `[source, flags]` of a `RegExp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct JsRule(String, String);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Compiled {
    /// A JS expression; the script runs only when it is true.
    pub guard: String,
    includes: Vec<JsRule>,
    excludes: Vec<JsRule>,
}

/// Inputs of [`compile`]: the script's own rules plus the user's additions.
#[derive(Debug, Clone, Default)]
pub struct Rules<'a> {
    pub matches: &'a [String],
    pub includes: &'a [String],
    pub excludes: &'a [String],
    pub exclude_matches: &'a [String],
    /// Domains or patterns the user added in the script's settings.
    pub user_matches: &'a [String],
    pub user_excludes: &'a [String],
}

/// A user entry: a bare domain becomes `*://*.domain/*`, anything else is a pattern or glob.
fn user_entry(entry: &str) -> String {
    let e = entry.trim();
    if e.contains("://") || e == "<all_urls>" || e.starts_with('/') || e.contains('*') {
        e.to_string()
    } else {
        format!("*://*.{}/*", e.trim_start_matches('.').to_ascii_lowercase())
    }
}

/// A rule as written: a match pattern where one is allowed, `/regex/`, or a glob.
fn rule(entry: &str, as_pattern: bool) -> JsRule {
    if as_pattern && let Some(regex) = pattern_regex(entry) {
        return JsRule(regex, String::new());
    }
    match regex_literal(entry) {
        Some((source, flags)) => JsRule(source, flags),
        None => JsRule(glob_regex(entry.trim()), "i".into()),
    }
}

pub fn compile(rules: &Rules) -> Compiled {
    let user = |entries: &[String]| -> Vec<JsRule> { entries.iter().map(|e| rule(&user_entry(e), true)).collect() };
    let listed = |entries: &[String], as_pattern: bool| -> Vec<JsRule> { entries.iter().map(|e| rule(e, as_pattern)).collect() };
    let mut includes = [listed(rules.matches, true), listed(rules.includes, false), user(rules.user_matches)].concat();
    if includes.is_empty() {
        includes.push(JsRule("^https?://".into(), String::new()));
    }
    let excludes = [listed(rules.exclude_matches, true), listed(rules.excludes, false), user(rules.user_excludes)].concat();
    let guard = format!(
        "(function(u){{u=String(u).split(\"#\")[0];var I={},E={};if(!/^(https?|file):/.test(u))return false;\
         function t(a){{for(var i=0;i<a.length;i++){{try{{if(new RegExp(a[i][0],a[i][1]).test(u))return true;}}catch(e){{}}}}return false;}}\
         return t(I)&&!t(E);}})(location.href)",
        serde_json::to_string(&includes).unwrap_or_default(),
        serde_json::to_string(&excludes).unwrap_or_default(),
    );
    Compiled { guard, includes, excludes }
}

impl Compiled {
    /// Does the script run on `url`? The same decision as the guard.
    pub fn matches(&self, url: &str) -> bool {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("file://")) {
            return false;
        }
        let url = url.split('#').next().unwrap_or_default();
        let test = |rules: &[JsRule]| {
            rules.iter().any(|JsRule(re, flags)| {
                regex::RegexBuilder::new(re).case_insensitive(flags.contains('i')).build().is_ok_and(|r| r.is_match(url))
            })
        };
        test(&self.includes) && !test(&self.excludes)
    }
}

/// Short "where it runs" text for the Extensions list: `youtube.com +2`, `All sites`.
pub fn site_summary(entries: &[String]) -> String {
    let mut hosts: Vec<String> = Vec::new();
    for e in entries {
        let e = e.trim();
        if matches!(e, "*" | "<all_urls>" | "*://*/*" | "http*://*/*" | "*://*" | "http*://*") {
            return "All sites".into();
        }
        let host = if let Some((_, rest)) = e.split_once("://") {
            let h = rest.split('/').next().unwrap_or_default();
            h.trim_start_matches("*.").trim_start_matches('*').trim_start_matches('.').to_string()
        } else if regex_literal(e).is_some() {
            "custom pattern".to_string()
        } else {
            e.trim_matches('*').trim_start_matches('.').to_string()
        };
        let host = host.trim_start_matches("www.").to_string();
        if host.is_empty() || host == "*" {
            return "All sites".into();
        }
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    match hosts.len() {
        0 => "All sites".into(),
        1 => hosts.remove(0),
        n => format!("{} +{}", hosts[0], n - 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn match_patterns() {
        let m = strings(&["*://*.youtube.com/*"]);
        let em = strings(&["https://music.youtube.com/*"]);
        let c = compile(&Rules { matches: &m, exclude_matches: &em, ..Rules::default() });
        assert!(c.matches("https://www.youtube.com/watch?v=1"));
        assert!(c.matches("https://youtube.com/"));
        assert!(!c.matches("https://music.youtube.com/x"));
        assert!(!c.matches("https://notyoutube.com/"));
        assert!(!c.matches("about:blank"));
        let q = strings(&["https://x.test/watch?v=*"]);
        let c = compile(&Rules { matches: &q, ..Rules::default() });
        assert!(c.matches("https://x.test/watch?v=3") && !c.matches("https://x.test/watchlist"));
    }

    #[test]
    fn globs_and_regexes() {
        let inc = strings(&["*://*.example.com/*", "/^https:\\/\\/a\\.test\\//i"]);
        let c = compile(&Rules { includes: &inc, ..Rules::default() });
        assert!(c.guard.contains("location.href") && c.guard.contains("a\\\\.test"));
        assert!(c.matches("https://www.example.com/p"));
        assert!(c.matches("HTTPS://A.TEST/x"));
        assert!(!c.matches("https://b.test/"));
    }

    #[test]
    fn excludes_and_user_rules() {
        let ex = strings(&["*://*/*login*"]);
        let um = strings(&["example.org"]);
        let ue = strings(&["https://example.org/private/*"]);
        let c = compile(&Rules { excludes: &ex, user_matches: &um, user_excludes: &ue, ..Rules::default() });
        assert!(c.matches("https://example.org/a") && c.matches("http://www.example.org/a"));
        assert!(!c.matches("https://example.org/login"));
        assert!(!c.matches("https://example.org/private/x"));
    }

    #[test]
    fn no_rules_means_all_web_pages_only() {
        let c = compile(&Rules::default());
        assert!(c.matches("http://a.test/"));
        assert!(!c.matches("data:text/html,x") && !c.matches("about:blank") && !c.matches("file:///etc/passwd"));
    }

    #[test]
    fn summaries() {
        assert_eq!(site_summary(&strings(&["*://*.youtube.com/*", "https://www.youtube.com/x", "*://a.b/*"])), "youtube.com +1");
        assert_eq!(site_summary(&strings(&[])), "All sites");
        assert_eq!(site_summary(&strings(&["*"])), "All sites");
        assert_eq!(site_summary(&strings(&["/x/"])), "custom pattern");
    }
}
