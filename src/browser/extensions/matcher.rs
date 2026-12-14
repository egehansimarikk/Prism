//! Where a userscript runs: `@match` / `@include` / `@exclude` /
//! `@exclude-match` turned into WebKit allow/block lists plus, when WebKit's
//! patterns cannot say it exactly, a JS guard evaluated against `location.href`.
//!
//! WebKit's `UserContentURLPattern` is `scheme://host/path` where the host may
//! start with `*.`, and the path is matched without the query string. Anything
//! else (globs, regexes, queries, `*` schemes) is widened to a superset for
//! WebKit and checked exactly by the guard. The allow list only ever names
//! `http`/`https` (and `file` when a pattern says so explicitly), so `about:`,
//! `data:` and Prism's New Tab page are never matched.

use serde::Serialize;

/// Every http(s) page: the WebKit allow list for "all sites".
pub const ALL_WEB: [&str; 2] = ["http://*/*", "https://*/*"];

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

    /// WebKit patterns covering at least this pattern.
    fn webkit(&self) -> Vec<String> {
        let schemes: &[&str] = match self.scheme.as_str() {
            "*" => &["http", "https"],
            "http" => &["http"],
            "https" => &["https"],
            _ => &["file"],
        };
        // WebKit compares the path only: cut at a query and match the rest.
        let path = match self.path.find('?') {
            Some(at) => format!("{}*", &self.path[..at]),
            None => self.path.clone(),
        };
        schemes
            .iter()
            .map(|s| if *s == "file" { format!("file://{path}") } else { format!("{s}://{}{path}", self.host) })
            .collect()
    }

    /// The WebKit pattern means exactly the same thing (no query part, and a
    /// trailing `*` so ignoring the query cannot widen the match).
    fn webkit_exact(&self) -> bool {
        !self.path.contains('?') && self.path.ends_with('*')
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

/// A glob that names a definite host: its WebKit superset (`*://*.x.com/*` → `http(s)://*.x.com/*`).
fn glob_superset(glob: &str) -> Option<Vec<String>> {
    let (scheme, rest) = glob.split_once("://")?;
    let schemes: &[&str] = match scheme {
        "*" | "http*" => &["http", "https"],
        "http" => &["http"],
        "https" => &["https"],
        _ => return None,
    };
    let host = rest.split('/').next()?.to_ascii_lowercase();
    let bare = host.strip_prefix("*.").unwrap_or(&host);
    if bare.is_empty() || bare.contains('*') || bare.contains(".tld") || bare.contains(':') || !rest.contains('/') {
        return None;
    }
    // `*.x.com` in WebKit also covers `x.com`: a superset, the guard is exact.
    let host = format!("*.{bare}");
    Some(schemes.iter().map(|s| format!("{s}://{host}/*")).collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct JsRule(String, String);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Compiled {
    pub allow: Vec<String>,
    pub block: Vec<String>,
    /// A JS expression; the script runs only when it is true.
    pub guard: Option<String>,
    include_rules: Vec<(String, bool)>,
    exclude_rules: Vec<(String, bool)>,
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

pub fn compile(rules: &Rules) -> Compiled {
    let mut allow: Vec<String> = Vec::new();
    let mut block: Vec<String> = Vec::new();
    let mut js_includes: Vec<JsRule> = Vec::new();
    let mut js_excludes: Vec<JsRule> = Vec::new();
    let mut include_rules = Vec::new();
    let mut exclude_rules = Vec::new();
    let mut exact = true;
    let mut broad = false;

    let user_matches: Vec<String> = rules.user_matches.iter().map(|e| user_entry(e)).collect();
    let user_excludes: Vec<String> = rules.user_excludes.iter().map(|e| user_entry(e)).collect();

    let mut add_include = |entry: &str, as_pattern: bool| {
        if as_pattern {
            if let Some(p) = MatchPattern::parse(entry) {
                allow.extend(p.webkit());
                exact &= p.webkit_exact();
                let re = p.regex();
                include_rules.push((re.clone(), false));
                js_includes.push(JsRule(re, String::new()));
                return;
            }
        }
        if let Some((source, flags)) = regex_literal(entry) {
            broad = true;
            exact = false;
            include_rules.push((source.clone(), flags.contains('i')));
            js_includes.push(JsRule(source, flags));
            return;
        }
        let glob = entry.trim();
        if glob == "*" {
            broad = true;
        } else {
            match glob_superset(glob) {
                Some(sup) => allow.extend(sup),
                None => broad = true,
            }
        }
        exact = false;
        let re = glob_regex(glob);
        include_rules.push((re.clone(), true));
        js_includes.push(JsRule(re, "i".into()));
    };
    for m in rules.matches {
        add_include(m, true);
    }
    for i in rules.includes {
        add_include(i, false);
    }
    for u in &user_matches {
        add_include(u, true);
    }
    let no_includes = rules.matches.is_empty() && rules.includes.is_empty() && user_matches.is_empty();

    let mut needs_guard_for_excludes = false;
    let mut add_exclude = |entry: &str, as_pattern: bool| {
        if as_pattern {
            if let Some(p) = MatchPattern::parse(entry) {
                if p.webkit_exact() {
                    block.extend(p.webkit());
                } else {
                    needs_guard_for_excludes = true;
                }
                let re = p.regex();
                exclude_rules.push((re.clone(), false));
                js_excludes.push(JsRule(re, String::new()));
                return;
            }
        }
        needs_guard_for_excludes = true;
        if let Some((source, flags)) = regex_literal(entry) {
            exclude_rules.push((source.clone(), flags.contains('i')));
            js_excludes.push(JsRule(source, flags));
        } else {
            let re = glob_regex(entry.trim());
            exclude_rules.push((re.clone(), true));
            js_excludes.push(JsRule(re, "i".into()));
        }
    };
    for e in rules.exclude_matches {
        add_exclude(e, true);
    }
    for e in rules.excludes {
        add_exclude(e, false);
    }
    for e in &user_excludes {
        add_exclude(e, true);
    }

    if no_includes || broad {
        allow = ALL_WEB.iter().map(|s| s.to_string()).collect();
    }
    allow.sort();
    allow.dedup();
    block.sort();
    block.dedup();

    let guard = (!no_includes && !exact || needs_guard_for_excludes).then(|| {
        let inc = if no_includes { "[]".to_string() } else { serde_json::to_string(&js_includes).unwrap_or_default() };
        let exc = serde_json::to_string(&js_excludes).unwrap_or_default();
        format!(
            "(function(u){{u=String(u).split(\"#\")[0];var I={inc},E={exc};\
             function t(a){{for(var i=0;i<a.length;i++){{try{{if(new RegExp(a[i][0],a[i][1]).test(u))return true;}}catch(e){{}}}}return false;}}\
             return (I.length===0||t(I))&&!t(E);}})(location.href)"
        )
    });
    Compiled { allow, block, guard, include_rules, exclude_rules }
}

impl Compiled {
    /// Does the script run on `url`? Mirrors the page-side guard; checked by
    /// the tests (Phase 5's Site Info list will use it).
    #[cfg(test)]
    pub fn matches(&self, url: &str) -> bool {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("file://")) {
            return false;
        }
        let url = url.split('#').next().unwrap_or_default();
        let test = |rules: &[(String, bool)]| {
            rules.iter().any(|(re, ci)| {
                regex::RegexBuilder::new(re).case_insensitive(*ci).build().is_ok_and(|r| r.is_match(url))
            })
        };
        let included = if self.include_rules.is_empty() {
            lower.starts_with("http://") || lower.starts_with("https://")
        } else {
            test(&self.include_rules)
        };
        included && !test(&self.exclude_rules)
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
    fn plain_match_patterns_need_no_guard() {
        let m = strings(&["*://*.youtube.com/*"]);
        let em = strings(&["https://music.youtube.com/*"]);
        let c = compile(&Rules { matches: &m, exclude_matches: &em, ..Rules::default() });
        assert_eq!(c.allow, vec!["http://*.youtube.com/*", "https://*.youtube.com/*"]);
        assert_eq!(c.block, vec!["https://music.youtube.com/*"]);
        assert_eq!(c.guard, None);
        assert!(c.matches("https://www.youtube.com/watch?v=1"));
        assert!(c.matches("https://youtube.com/"));
        assert!(!c.matches("https://music.youtube.com/x"));
        assert!(!c.matches("https://notyoutube.com/"));
        assert!(!c.matches("about:blank"));
    }

    #[test]
    fn globs_regexes_and_queries_use_the_guard() {
        let inc = strings(&["*://*.example.com/*", "/^https:\\/\\/a\\.test\\//i"]);
        let c = compile(&Rules { includes: &inc, ..Rules::default() });
        assert_eq!(c.allow, ALL_WEB.map(String::from).to_vec(), "a regex include widens to all sites");
        let guard = c.guard.as_deref().unwrap();
        assert!(guard.contains("location.href") && guard.contains("a\\\\.test"));
        assert!(c.matches("https://www.example.com/p"));
        assert!(c.matches("HTTPS://A.TEST/x"));
        assert!(!c.matches("https://b.test/"));

        let only_glob = strings(&["https://*.github.com/*/issues*"]);
        let c = compile(&Rules { includes: &only_glob, ..Rules::default() });
        assert_eq!(c.allow, vec!["https://*.github.com/*"], "a host-bound glob narrows the allow list");
        assert!(c.guard.is_some());

        let q = strings(&["https://x.test/watch?v=*"]);
        let c = compile(&Rules { matches: &q, ..Rules::default() });
        assert_eq!(c.allow, vec!["https://x.test/watch*"]);
        assert!(c.guard.is_some(), "WebKit ignores the query, so the guard checks it");
        assert!(c.matches("https://x.test/watch?v=3") && !c.matches("https://x.test/watchlist"));
    }

    #[test]
    fn excludes_and_user_rules() {
        let ex = strings(&["*://*/*login*"]);
        let um = strings(&["example.org"]);
        let ue = strings(&["https://example.org/private/*"]);
        let c = compile(&Rules { excludes: &ex, user_matches: &um, user_excludes: &ue, ..Rules::default() });
        assert_eq!(c.allow, vec!["http://*.example.org/*", "https://*.example.org/*"]);
        assert_eq!(c.block, vec!["https://example.org/private/*"]);
        assert!(c.guard.is_some(), "a glob exclude needs the guard");
        assert!(c.matches("https://example.org/a"));
        assert!(!c.matches("https://example.org/login"));
        assert!(!c.matches("https://example.org/private/x"));
    }

    #[test]
    fn no_rules_means_all_web_pages_only() {
        let c = compile(&Rules::default());
        assert_eq!(c.allow, ALL_WEB.map(String::from).to_vec());
        assert_eq!(c.guard, None);
        assert!(c.matches("http://a.test/"));
        assert!(!c.matches("data:text/html,x") && !c.matches("about:blank") && !c.matches("file:///etc/passwd"));
        let all = strings(&["<all_urls>"]);
        assert_eq!(compile(&Rules { matches: &all, ..Rules::default() }).allow, ALL_WEB.map(String::from).to_vec());
    }

    #[test]
    fn summaries() {
        assert_eq!(site_summary(&strings(&["*://*.youtube.com/*", "https://www.youtube.com/x", "*://a.b/*"])), "youtube.com +1");
        assert_eq!(site_summary(&strings(&[])), "All sites");
        assert_eq!(site_summary(&strings(&["*"])), "All sites");
        assert_eq!(site_summary(&strings(&["/x/"])), "custom pattern");
    }
}
