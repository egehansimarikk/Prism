//! Metadata blocks of userscripts (`// ==UserScript==`) and user styles
//! (`/* ==UserStyle== */`), as written for Tampermonkey, Violentmonkey and Stylus.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Script,
    Style,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Script => "script",
            Kind::Style => "style",
        }
    }

    pub fn parse(s: &str) -> Self {
        if s == "style" { Kind::Style } else { Kind::Script }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Kind::Script => "user.js",
            Kind::Style => "user.css",
        }
    }
}

/// When a userscript runs (`@run-at`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RunAt {
    DocumentStart,
    DocumentBody,
    DocumentEnd,
    #[default]
    DocumentIdle,
    /// Tampermonkey's context-menu scripts; Prism has no page context menu hook.
    ContextMenu,
}

impl RunAt {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "document-start" => Self::DocumentStart,
            "document-body" => Self::DocumentBody,
            "document-end" => Self::DocumentEnd,
            "document-idle" => Self::DocumentIdle,
            "context-menu" => Self::ContextMenu,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DocumentStart => "document-start",
            Self::DocumentBody => "document-body",
            Self::DocumentEnd => "document-end",
            Self::DocumentIdle => "document-idle",
            Self::ContextMenu => "context-menu",
        }
    }
}

/// Violentmonkey's `@inject-into` (also a per-script override in Prism).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InjectInto {
    /// Isolated world when the script uses a privileged GM API, else the page.
    #[default]
    Auto,
    Page,
    /// Violentmonkey calls the isolated world "content".
    Content,
}

impl InjectInto {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "page" => Self::Page,
            "content" => Self::Content,
            _ => Self::Auto,
        }
    }
}

/// `@resource <name> <url>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub name: String,
    pub url: String,
}

/// A Stylus `@var` declaration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StyleVar {
    /// text, color, checkbox, select, number, range (dropdown/image are read as select).
    pub kind: String,
    pub name: String,
    pub label: String,
    pub default: String,
    /// `(value, label)` pairs of a select.
    pub options: Vec<(String, String)>,
    /// Appended to number and range values (`px`, `%`, …).
    pub unit: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Meta {
    pub kind: Kind,
    pub name: String,
    pub namespace: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub homepage: String,
    pub icon: String,
    pub matches: Vec<String>,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub exclude_matches: Vec<String>,
    pub run_at: RunAt,
    /// Normalised to `GM_*` names (`GM.xmlHttpRequest` → `GM_xmlhttpRequest`).
    pub grants: Vec<String>,
    pub connects: Vec<String>,
    pub requires: Vec<String>,
    pub resources: Vec<Resource>,
    pub noframes: bool,
    pub inject_into: InjectInto,
    pub update_url: String,
    pub download_url: String,
    /// UserCSS: `default`, `uso`, `stylus`, `less`.
    pub preprocessor: String,
    pub vars: Vec<StyleVar>,
    /// Problems worth showing at install (unsupported keys or values).
    pub warnings: Vec<String>,
}

/// GM APIs that need Rust (storage, network, tabs, install-time resources);
/// a script granted any of them runs in an isolated world.
pub const PRIVILEGED_GRANTS: &[&str] = &[
    "GM_getValue",
    "GM_setValue",
    "GM_deleteValue",
    "GM_listValues",
    "GM_getValues",
    "GM_setValues",
    "GM_deleteValues",
    "GM_addValueChangeListener",
    "GM_removeValueChangeListener",
    "GM_xmlhttpRequest",
    "GM_openInTab",
    "GM_getResourceText",
    "GM_getResourceURL",
    // Commands are listed in Site Info and run in the script's own world.
    "GM_registerMenuCommand",
];

/// Grants Prism implements (others are installed but reported as unsupported).
const SUPPORTED_GRANTS: &[&str] = &[
    "none",
    "unsafeWindow",
    "GM_info",
    "GM_addStyle",
    "GM_addElement",
    "GM_log",
    "GM_registerMenuCommand",
    "GM_unregisterMenuCommand",
    "GM_notification",
    "GM_setClipboard",
    "window.close",
    "window.focus",
];

/// `GM.getValue` → `GM_getValue`, `GM.xmlHttpRequest` → `GM_xmlhttpRequest`, `GM.getResourceUrl` → `GM_getResourceURL`.
pub fn normalize_grant(grant: &str) -> String {
    let g = grant.trim();
    let Some(rest) = g.strip_prefix("GM.") else { return g.to_string() };
    match rest {
        "xmlHttpRequest" => "GM_xmlhttpRequest".into(),
        "getResourceUrl" => "GM_getResourceURL".into(),
        other => format!("GM_{other}"),
    }
}

impl Meta {
    pub fn has_grant(&self, grant: &str) -> bool {
        self.grants.iter().any(|g| g == grant)
    }

    /// Uses an API that needs the isolated world and the Rust channel.
    pub fn is_privileged(&self) -> bool {
        self.grants.iter().any(|g| PRIVILEGED_GRANTS.contains(&g.as_str()))
    }

    pub fn display_name(&self) -> &str {
        if self.name.is_empty() { "Untitled" } else { &self.name }
    }
}

/// Parse the metadata of a userscript or user style. `kind` is guessed from
/// the block that is present (`==UserStyle==` wins over `==UserScript==`).
pub fn parse(source: &str) -> Result<Meta, String> {
    if source.contains("==UserStyle==") {
        parse_style(source)
    } else if source.contains("==UserScript==") {
        parse_script(source)
    } else {
        Err("No ==UserScript== or ==UserStyle== metadata block found.".into())
    }
}

fn parse_script(source: &str) -> Result<Meta, String> {
    let mut meta = Meta { kind: Kind::Script, ..Meta::default() };
    let mut inside = false;
    let mut closed = false;
    let mut localized_name = None;
    for raw in source.lines() {
        let line = raw.trim();
        if !inside {
            if line.starts_with("//") && line.trim_start_matches('/').trim() == "==UserScript==" {
                inside = true;
            }
            continue;
        }
        if line.starts_with("//") && line.trim_start_matches('/').trim() == "==/UserScript==" {
            closed = true;
            break;
        }
        let Some(body) = line.strip_prefix("//") else { continue };
        let body = body.trim();
        let Some(body) = body.strip_prefix('@') else { continue };
        let (key, value) = split_key(body);
        apply_script_key(&mut meta, key, value, &mut localized_name);
    }
    if !closed {
        return Err("The ==UserScript== block is not closed with // ==/UserScript==.".into());
    }
    if meta.name.is_empty() {
        meta.name = localized_name.unwrap_or_default();
    }
    if meta.name.trim().is_empty() {
        return Err("The script has no @name.".into());
    }
    if meta.grants.is_empty() {
        meta.grants.push("none".into());
    }
    let unsupported: Vec<&String> = meta
        .grants
        .iter()
        .filter(|g| !SUPPORTED_GRANTS.contains(&g.as_str()) && !PRIVILEGED_GRANTS.contains(&g.as_str()))
        .collect();
    if !unsupported.is_empty() {
        let list: Vec<&str> = unsupported.iter().map(|s| s.as_str()).collect();
        meta.warnings.push(format!("Not supported by Prism: {}", list.join(", ")));
    }
    if meta.run_at == RunAt::ContextMenu {
        meta.warnings.push("@run-at context-menu is not supported; the script runs when the page is idle.".into());
    }
    Ok(meta)
}

fn split_key(body: &str) -> (&str, &str) {
    match body.find(char::is_whitespace) {
        Some(at) => (&body[..at], body[at..].trim()),
        None => (body, ""),
    }
}

fn apply_script_key(meta: &mut Meta, key: &str, value: &str, localized_name: &mut Option<String>) {
    let push = |list: &mut Vec<String>, v: &str| {
        if !v.is_empty() {
            list.push(v.to_string());
        }
    };
    // Localized variants (`@name:de`) only fill in a missing plain value.
    if let Some((base, _locale)) = key.split_once(':') {
        if base == "name" && localized_name.is_none() {
            *localized_name = Some(value.to_string());
        }
        if base == "description" && meta.description.is_empty() {
            meta.description = value.to_string();
        }
        return;
    }
    match key {
        "name" => meta.name = value.to_string(),
        "namespace" => meta.namespace = value.to_string(),
        "version" => meta.version = value.to_string(),
        "description" => meta.description = value.to_string(),
        "author" => meta.author = value.to_string(),
        "homepage" | "homepageURL" | "website" | "source" => {
            if meta.homepage.is_empty() {
                meta.homepage = value.to_string();
            }
        }
        "icon" | "iconURL" | "defaulticon" => meta.icon = value.to_string(),
        "match" => push(&mut meta.matches, value),
        "include" => push(&mut meta.includes, value),
        "exclude" => push(&mut meta.excludes, value),
        "exclude-match" => push(&mut meta.exclude_matches, value),
        "run-at" => match RunAt::parse(value) {
            Some(r) => meta.run_at = r,
            None => meta.warnings.push(format!("Unknown @run-at {value:?}; using document-idle.")),
        },
        "grant" => {
            if !value.is_empty() {
                let g = normalize_grant(value);
                if !meta.grants.contains(&g) {
                    meta.grants.push(g);
                }
            }
        }
        "connect" => push(&mut meta.connects, &value.to_ascii_lowercase()),
        "require" => push(&mut meta.requires, value),
        "resource" => {
            let (name, url) = split_key(value);
            if !name.is_empty() && !url.is_empty() {
                meta.resources.push(Resource { name: name.to_string(), url: url.to_string() });
            }
        }
        "noframes" => meta.noframes = true,
        "inject-into" => meta.inject_into = InjectInto::parse(value),
        "updateURL" => meta.update_url = value.to_string(),
        "downloadURL" | "installURL" => meta.download_url = value.to_string(),
        _ => {}
    }
}

fn parse_style(source: &str) -> Result<Meta, String> {
    let start = source.find("==UserStyle==").ok_or("No ==UserStyle== block.")?;
    let end = source[start..]
        .find("==/UserStyle==")
        .map(|e| start + e)
        .ok_or("The ==UserStyle== block is not closed with ==/UserStyle==.")?;
    let block = &source[start + "==UserStyle==".len()..end];
    let mut meta = Meta { kind: Kind::Style, preprocessor: "default".into(), ..Meta::default() };

    // `@var` values may span lines (`{ … }` objects), so join continuation lines.
    let mut entries: Vec<String> = Vec::new();
    for raw in block.lines() {
        let line = raw.trim().trim_start_matches('*').trim();
        if line.starts_with('@') || entries.is_empty() {
            entries.push(line.to_string());
        } else if let Some(last) = entries.last_mut() {
            if bracket_depth(last) > 0 {
                last.push(' ');
                last.push_str(line);
            }
        }
    }
    for entry in entries {
        let Some(body) = entry.strip_prefix('@') else { continue };
        let (key, value) = split_key(body);
        match key {
            "name" => meta.name = value.to_string(),
            "namespace" => meta.namespace = value.to_string(),
            "version" => meta.version = value.to_string(),
            "description" => meta.description = value.to_string(),
            "author" => meta.author = value.to_string(),
            "homepageURL" | "supportURL" if meta.homepage.is_empty() => meta.homepage = value.to_string(),
            "updateURL" => meta.update_url = value.to_string(),
            "preprocessor" => meta.preprocessor = value.to_ascii_lowercase(),
            "var" | "advanced" => match parse_var(value) {
                Some(v) => meta.vars.push(v),
                None => meta.warnings.push(format!("Could not read @var {value:?}.")),
            },
            _ => {}
        }
    }
    if meta.name.trim().is_empty() {
        return Err("The style has no @name.".into());
    }
    if !matches!(meta.preprocessor.as_str(), "default" | "uso") {
        return Err(format!(
            "The {} preprocessor is not supported; Prism reads plain CSS (\"default\" or \"uso\").",
            meta.preprocessor
        ));
    }
    Ok(meta)
}

fn bracket_depth(s: &str) -> i32 {
    s.chars().fold(0, |d, c| match c {
        '{' | '[' => d + 1,
        '}' | ']' => d - 1,
        _ => d,
    })
}

/// Read one quoted or bare token from the front of `s`.
fn take_token(s: &str) -> (String, &str) {
    let s = s.trim_start();
    if let Some(q) = s.chars().next().filter(|c| *c == '"' || *c == '\'') {
        if let Some(end) = s[1..].find(q) {
            return (s[1..1 + end].to_string(), &s[end + 2..]);
        }
    }
    match s.find(char::is_whitespace) {
        Some(at) => (s[..at].to_string(), &s[at..]),
        None => (s.to_string(), ""),
    }
}

/// `@var <type> <name> <label> <default>`.
fn parse_var(value: &str) -> Option<StyleVar> {
    let (kind, rest) = take_token(value);
    let (name, rest) = take_token(rest);
    let (label, rest) = take_token(rest);
    let raw = rest.trim();
    if name.is_empty() {
        return None;
    }
    let kind = match kind.as_str() {
        "dropdown" | "image" => "select".to_string(),
        k => k.to_string(),
    };
    let mut var = StyleVar { kind: kind.clone(), name, label, ..StyleVar::default() };
    match kind.as_str() {
        "select" => {
            let parsed: serde_json::Value = serde_json::from_str(&raw.replace('\'', "\"")).ok()?;
            let mut default = None;
            match parsed {
                serde_json::Value::Array(items) => {
                    for item in items {
                        let s = item.as_str()?.to_string();
                        let star = s.ends_with('*');
                        let s = s.trim_end_matches('*').to_string();
                        let (value, label) = match s.split_once(':') {
                            Some((v, l)) => (v.to_string(), l.to_string()),
                            None => (s.clone(), s.clone()),
                        };
                        if star {
                            default = Some(value.clone());
                        }
                        var.options.push((value, label));
                    }
                }
                serde_json::Value::Object(map) => {
                    for (label, value) in map {
                        let star = label.ends_with('*');
                        let label = label.trim_end_matches('*').to_string();
                        let value = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
                        if star {
                            default = Some(value.clone());
                        }
                        var.options.push((value, label));
                    }
                }
                _ => return None,
            }
            var.default = default.or_else(|| var.options.first().map(|o| o.0.clone()))?;
        }
        "number" | "range" if raw.starts_with('[') => {
            // [default, min, max, step, "unit"] (unit may appear anywhere).
            let parsed: Vec<serde_json::Value> = serde_json::from_str(&raw.replace('\'', "\"")).ok()?;
            for item in &parsed {
                if let Some(unit) = item.as_str() {
                    var.unit = unit.to_string();
                }
            }
            var.default = parsed.iter().find(|v| v.is_number()).map(|v| v.to_string()).unwrap_or_default();
        }
        "checkbox" => var.default = if raw.trim_matches(['"', '\'']) == "1" { "1".into() } else { "0".into() },
        _ => var.default = raw.trim_matches(['"', '\'']).to_string(),
    }
    Some(var)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = r#"
// ==UserScript==
// @name         Return YouTube Dislike
// @name:de      Rückkehr
// @namespace    https://www.returnyoutubedislike.com/
// @version      3.1.5
// @description  Return of the YouTube Dislike
// @match        *://*.youtube.com/*
// @exclude      *://music.youtube.com/*
// @grant        GM.xmlHttpRequest
// @grant        GM_addStyle
// @grant        GM_cookie
// @connect      youtube.com
// @require      https://cdn.example/lib.js
// @resource     css https://cdn.example/a.css
// @run-at       document-end
// @noframes
// ==/UserScript==
console.log(1);
"#;

    #[test]
    fn userscript_block() {
        let m = parse(SCRIPT).unwrap();
        assert_eq!(m.kind, Kind::Script);
        assert_eq!(m.name, "Return YouTube Dislike", "the plain name wins over a localized one");
        assert_eq!(m.matches, vec!["*://*.youtube.com/*"]);
        assert_eq!(m.excludes, vec!["*://music.youtube.com/*"]);
        assert_eq!(m.grants, vec!["GM_xmlhttpRequest", "GM_addStyle", "GM_cookie"]);
        assert!(m.is_privileged());
        assert_eq!(m.connects, vec!["youtube.com"]);
        assert_eq!(m.run_at, RunAt::DocumentEnd);
        assert!(m.noframes);
        assert_eq!(m.resources[0], Resource { name: "css".into(), url: "https://cdn.example/a.css".into() });
        assert!(m.warnings.iter().any(|w| w.contains("GM_cookie")));
    }

    #[test]
    fn defaults_and_errors() {
        let m = parse("// ==UserScript==\n// @name:fr Bonjour\n// ==/UserScript==\n").unwrap();
        assert_eq!(m.name, "Bonjour", "a localized name fills a missing one");
        assert_eq!(m.grants, vec!["none"]);
        assert!(!m.is_privileged());
        assert_eq!(m.run_at, RunAt::DocumentIdle);
        assert!(parse("// ==UserScript==\n// @name x\n").is_err(), "unclosed block");
        assert!(parse("// ==UserScript==\n// ==/UserScript==\n").is_err(), "no name");
        assert!(parse("console.log(1)").is_err());
        assert_eq!(normalize_grant("GM.getResourceUrl"), "GM_getResourceURL");
    }

    #[test]
    fn userstyle_block_and_vars() {
        let css = r#"/* ==UserStyle==
@name        Dark Example
@namespace   example.org
@version     1.0.0
@preprocessor default
@var color accent "Accent colour" #ff5500
@var checkbox rounded "Round corners" 1
@var select theme "Theme" ["dark:Dark*", "light:Light"]
@var range size "Font size" [16, 8, 32, 1, "px"]
@var text font 'Font family' "Inter, sans-serif"
==/UserStyle== */
@-moz-document domain("example.org") { body { color: var(--accent); } }
"#;
        let m = parse(css).unwrap();
        assert_eq!(m.kind, Kind::Style);
        assert_eq!(m.name, "Dark Example");
        assert_eq!(m.vars.len(), 5);
        assert_eq!(m.vars[0].default, "#ff5500");
        assert_eq!(m.vars[0].label, "Accent colour");
        assert_eq!(m.vars[1].default, "1");
        assert_eq!(m.vars[2].default, "dark");
        assert_eq!(m.vars[2].options, vec![("dark".into(), "Dark".into()), ("light".into(), "Light".into())]);
        assert_eq!((m.vars[3].default.as_str(), m.vars[3].unit.as_str()), ("16", "px"));
        assert_eq!(m.vars[4].default, "Inter, sans-serif");

        let stylus = "/* ==UserStyle==\n@name s\n@preprocessor stylus\n==/UserStyle== */";
        assert!(parse(stylus).unwrap_err().contains("stylus"));
    }
}
