//! UserCSS (Stylus) → WebKit user style sheets.
//!
//! Each `@-moz-document` section becomes its own sheet with a WebKit allow
//! list; code outside any section applies to every http(s) page. Conditions
//! WebKit patterns cannot express (`regexp()`, a `url-prefix()` that ends in
//! the middle of a host name, URLs with a query) are collected separately and
//! applied by a small script that tests `location.href`.

use std::collections::HashMap;

use super::matcher::ALL_WEB;
use super::meta::Meta;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Section {
    pub css: String,
    /// WebKit allow list; empty means the section is handled only by `regexps`.
    pub allow: Vec<String>,
    /// Full-match regexes (JS syntax) tested by the helper script.
    pub regexps: Vec<String>,
}

/// Split `source` (metadata comment included) into sections, with `@var` values applied.
pub fn compile(source: &str, meta: &Meta, values: &HashMap<String, String>) -> Vec<Section> {
    let body = strip_meta(source);
    let body = if meta.preprocessor == "uso" { substitute_uso(&body, meta, values) } else { body };
    let prelude = if meta.preprocessor == "uso" { String::new() } else { var_prelude(meta, values) };

    let mut sections = Vec::new();
    let mut global = String::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = body[i + 2..].find("*/").map(|e| i + 2 + e + 2).unwrap_or(bytes.len());
            }
            b'"' | b'\'' => i = skip_string(bytes, i),
            b'@' if at_document(&body[i..]).is_some() => {
                global.push_str(&body[last..i]);
                let keyword_len = at_document(&body[i..]).unwrap_or(0);
                let Some(open) = body[i..].find('{').map(|o| i + o) else { break };
                let conditions = &body[i + keyword_len..open];
                let close = matching_brace(bytes, open);
                let css = body[open + 1..close.min(bytes.len())].to_string();
                let mut section = conditions_to_section(conditions);
                section.css = format!("{prelude}{css}");
                if !section.css.trim().is_empty() {
                    sections.push(section);
                }
                i = (close + 1).min(bytes.len());
                last = i;
                continue;
            }
            _ => i += 1,
        }
    }
    global.push_str(&body[last.min(body.len())..]);
    if has_rules(&global) {
        sections.insert(
            0,
            Section { css: format!("{prelude}{global}"), allow: ALL_WEB.map(String::from).to_vec(), regexps: Vec::new() },
        );
    }
    sections
}

/// Length of `@-moz-document` / `@document` at the start of `s`, if present.
fn at_document(s: &str) -> Option<usize> {
    ["@-moz-document", "@document"].iter().find(|k| s.starts_with(*k)).map(|k| k.len())
}

/// Index after the closing quote of the string starting at `i`.
fn skip_string(bytes: &[u8], i: usize) -> usize {
    let quote = bytes[i];
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            c if c == quote => return j + 1,
            _ => j += 1,
        }
    }
    bytes.len()
}

/// Index of the `}` matching the `{` at `open` (or the end of input).
fn matching_brace(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0;
    let mut j = open;
    while j < bytes.len() {
        match bytes[j] {
            b'/' if bytes.get(j + 1) == Some(&b'*') => {
                j = find_from(bytes, j + 2, b"*/").map(|e| e + 2).unwrap_or(bytes.len());
                continue;
            }
            b'"' | b'\'' => {
                j = skip_string(bytes, j);
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return j;
                }
            }
            _ => {}
        }
        j += 1;
    }
    bytes.len()
}

fn find_from(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

/// Remove the `/* ==UserStyle== … ==/UserStyle== */` comment.
fn strip_meta(source: &str) -> String {
    let Some(start) = source.find("==UserStyle==") else { return source.to_string() };
    let comment_start = source[..start].rfind("/*").unwrap_or(start);
    let Some(end) = source[start..].find("==/UserStyle==").map(|e| start + e) else { return source.to_string() };
    let comment_end = source[end..].find("*/").map(|e| end + e + 2).unwrap_or(end);
    format!("{}{}", &source[..comment_start], &source[comment_end..])
}

/// True when `css` contains something besides whitespace and comments.
fn has_rules(css: &str) -> bool {
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        if !rest[..start].trim().is_empty() {
            return true;
        }
        rest = rest[start + 2..].find("*/").map(|e| &rest[start + 2 + e + 2..]).unwrap_or("");
    }
    !rest.trim().is_empty()
}

/// The value of each `@var` (user value, else default), formatted for CSS.
fn var_values(meta: &Meta, values: &HashMap<String, String>) -> Vec<(String, String)> {
    meta.vars
        .iter()
        .map(|v| {
            let raw = values.get(&v.name).cloned().unwrap_or_else(|| v.default.clone());
            let value = match v.kind.as_str() {
                "number" | "range" => format!("{raw}{}", v.unit),
                _ => raw,
            };
            (v.name.clone(), value)
        })
        .collect()
}

/// Stylus' default preprocessor: every `@var` becomes a custom property on `:root`.
fn var_prelude(meta: &Meta, values: &HashMap<String, String>) -> String {
    if meta.vars.is_empty() {
        return String::new();
    }
    let decls: Vec<String> = var_values(meta, values)
        .into_iter()
        .map(|(name, value)| format!("--{name}: {};", sanitize_value(&value)))
        .collect();
    format!(":root {{ {} }}\n", decls.join(" "))
}

/// The USO preprocessor: `/*[[name]]*/` is replaced by the value.
fn substitute_uso(css: &str, meta: &Meta, values: &HashMap<String, String>) -> String {
    let mut out = css.to_string();
    for (name, value) in var_values(meta, values) {
        out = out.replace(&format!("/*[[{name}]]*/"), &sanitize_value(&value));
    }
    out
}

/// A user-entered value must not end the declaration or the block it is in.
fn sanitize_value(value: &str) -> String {
    value.chars().filter(|c| !matches!(c, ';' | '{' | '}' | '<')).collect()
}

/// Parse `url(...), url-prefix(...), domain(...), regexp(...)`.
fn conditions_to_section(conditions: &str) -> Section {
    let mut section = Section::default();
    let mut rest = conditions.trim();
    while !rest.is_empty() {
        let Some(open) = rest.find('(') else { break };
        let func = rest[..open].trim().trim_start_matches(',').trim().to_ascii_lowercase();
        let after = &rest[open + 1..];
        let (arg, remaining) = read_argument(after);
        rest = remaining.trim_start().trim_start_matches(',').trim_start();
        match func.as_str() {
            "domain" => {
                let d = arg.trim().trim_start_matches("*.").to_ascii_lowercase();
                if !d.is_empty() && !d.contains(['/', '*']) {
                    section.allow.extend(["http", "https"].map(|s| format!("{s}://*.{d}/*")));
                }
            }
            "url" => match exact_url(&arg) {
                Some(p) => section.allow.extend(p),
                None => section.regexps.push(regex::escape(&arg)),
            },
            "url-prefix" => match prefix_pattern(&arg) {
                Some(p) => section.allow.extend(p),
                None => section.regexps.push(format!("{}.*", regex::escape(&arg))),
            },
            "regexp" => section.regexps.push(arg),
            _ => {}
        }
    }
    section.allow.sort();
    section.allow.dedup();
    section
}

/// Read a quoted or bare argument up to the closing `)`.
fn read_argument(s: &str) -> (String, &str) {
    let t = s.trim_start();
    if let Some(q) = t.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let mut out = String::new();
        let mut chars = t[1..].char_indices();
        while let Some((idx, c)) = chars.next() {
            match c {
                '\\' => {
                    if let Some((_, n)) = chars.next() {
                        out.push(n);
                    }
                }
                c if c == q => {
                    let after = &t[1 + idx + 1..];
                    let close = after.find(')').map(|p| p + 1).unwrap_or(after.len());
                    return (out, &after[close..]);
                }
                c => out.push(c),
            }
        }
        return (out, "");
    }
    match t.find(')') {
        Some(at) => (t[..at].trim().to_string(), &t[at + 1..]),
        None => (t.trim().to_string(), ""),
    }
}

/// `https://host/path` with a complete host and no query.
fn split_web_url(url: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let (host, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, ""),
    };
    if host.is_empty() || host.ends_with('.') || host.contains(['*', ':', '?', '#']) || path.contains(['?', '#', '*']) {
        return None;
    }
    Some((scheme, host, path))
}

fn exact_url(url: &str) -> Option<Vec<String>> {
    let (scheme, host, path) = split_web_url(url)?;
    let path = if path.is_empty() { "/" } else { path };
    Some(vec![format!("{scheme}://{}{path}", host.to_ascii_lowercase())])
}

fn prefix_pattern(prefix: &str) -> Option<Vec<String>> {
    let (scheme, host, path) = split_web_url(prefix)?;
    // Without a `/` the prefix may stop inside the host (`https://www.goo`).
    if path.is_empty() {
        return None;
    }
    Some(vec![format!("{scheme}://{}{path}*", host.to_ascii_lowercase())])
}

/// Script (isolated world, all frames, document start) that applies the
/// regexp-only sections. `sheets` pairs each CSS text with its regexes.
pub fn regexp_helper(sheets: &[(String, Vec<String>)]) -> String {
    let data = serde_json::to_string(sheets).unwrap_or_else(|_| "[]".into());
    format!(
        r##"(function(){{var S={data};var u=String(location.href).split("#")[0];var css="";
for(var i=0;i<S.length;i++){{for(var j=0;j<S[i][1].length;j++){{try{{if(new RegExp("^(?:"+S[i][1][j]+")$").test(u)){{css+=S[i][0]+"\n";break;}}}}catch(e){{}}}}}}
if(!css)return;
try{{var s=new CSSStyleSheet();s.replaceSync(css);document.adoptedStyleSheets=document.adoptedStyleSheets.concat([s]);return;}}catch(e){{}}
var el=document.createElement("style");el.textContent=css;(document.head||document.documentElement).appendChild(el);}})();"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::extensions::meta;

    const STYLE: &str = r#"/* ==UserStyle==
@name        Test
@var color accent "Accent" #ff5500
@var range pad "Padding" [4, 0, 16, 1, "px"]
==/UserStyle== */
html { outline: 1px solid red; } /* global */
@-moz-document domain("example.org"), url-prefix("https://docs.test/guide") {
  a { color: var(--accent) !important; }
  @media (max-width: 600px) { a { padding: var(--pad); } }
}
@-moz-document regexp("https://.*\\.wiki/.*"), url-prefix("https://www.goo") {
  p { margin: 0; content: "}"; }
}
"#;

    #[test]
    fn sections_and_patterns() {
        let m = meta::parse(STYLE).unwrap();
        let mut values = HashMap::new();
        values.insert("accent".to_string(), "#00ff00; } body { x".to_string());
        let s = compile(STYLE, &m, &values);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].allow, ALL_WEB.map(String::from).to_vec());
        assert!(s[0].css.contains("outline"));
        assert!(!s[0].css.contains("==UserStyle=="), "the metadata comment is not CSS");
        assert_eq!(
            s[1].allow,
            vec!["http://*.example.org/*", "https://*.example.org/*", "https://docs.test/guide*"]
        );
        assert!(s[1].css.contains("@media") && s[1].css.contains("padding: var(--pad)"), "nested blocks survive");
        assert!(s[1].css.starts_with(":root { --accent: #00ff00  body  x; --pad: 4px; }"), "{}", s[1].css);
        assert!(s[2].allow.is_empty());
        assert_eq!(s[2].regexps, vec!["https://.*\\.wiki/.*".to_string(), "https://www\\.goo.*".to_string()]);
        assert!(s[2].css.contains("content: \"}\""), "a brace inside a string does not end the section");
    }

    #[test]
    fn uso_substitution_and_no_global() {
        let src = "/* ==UserStyle==\n@name u\n@preprocessor uso\n@var text w \"Width\" 10px\n==/UserStyle== */\n\
                   @-moz-document url(\"https://a.test/\") { div { width: /*[[w]]*/; } }";
        let m = meta::parse(src).unwrap();
        let s = compile(src, &m, &HashMap::new());
        assert_eq!(s.len(), 1, "only comments outside sections: no global sheet");
        assert_eq!(s[0].allow, vec!["https://a.test/"]);
        assert!(s[0].css.contains("width: 10px;"));
        assert!(regexp_helper(&[("p{}".into(), vec!["x".into()])]).contains(r#"[["p{}",["x"]]]"#));
    }
}
