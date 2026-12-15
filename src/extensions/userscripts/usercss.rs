//! UserCSS (Stylus) sections and the script that applies them.
//!
//! Each `@-moz-document` section becomes a sheet with the regular expressions
//! of the addresses it applies to; code outside any section applies to every
//! http(s) page. One script, run before anything else in each document, adds
//! the sheets that match as constructed style sheets, which a page's content
//! security policy does not block.

use std::collections::HashMap;

use super::matcher::pattern_regex;
use super::meta::Meta;

/// Every http(s) page.
pub const ALL_WEB: &str = "https?://.*";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Section {
    pub css: String,
    /// Regular expressions (JS syntax) that must match the whole address.
    pub addresses: Vec<String>,
    /// The sites in words, for "where it runs".
    pub sites: Vec<String>,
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
            Section { css: format!("{prelude}{global}"), addresses: vec![ALL_WEB.into()], sites: vec!["*".into()] },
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
        if arg.is_empty() {
            continue;
        }
        let escaped = regex::escape(&arg);
        let (address, site) = match func.as_str() {
            "domain" => {
                let domain = arg.trim().trim_start_matches("*.").to_ascii_lowercase();
                let pattern = format!("*://*.{domain}/*");
                match pattern_regex(&pattern) {
                    Some(regex) if !domain.contains(['/', '*']) => (regex, pattern),
                    _ => continue,
                }
            }
            // A bare host also matches with the slash browsers add.
            "url" if arg.matches('/').count() == 2 => (format!("{escaped}/?"), arg),
            "url" => (escaped, arg),
            "url-prefix" => (format!("{escaped}.*"), format!("{arg}*")),
            "regexp" => (arg.clone(), format!("/{arg}/")),
            _ => continue,
        };
        section.addresses.push(address);
        section.sites.push(site);
    }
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

/// The script that applies `sheets` (CSS text and addresses).
pub fn applier(sheets: &[(String, Vec<String>)]) -> String {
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
    use crate::extensions::userscripts::meta;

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
        assert_eq!(s[0].addresses, [ALL_WEB]);
        assert!(s[0].css.contains("outline"));
        assert!(!s[0].css.contains("==UserStyle=="), "the metadata comment is not CSS");
        let applies = |section: &Section, url: &str| {
            section.addresses.iter().any(|a| regex::Regex::new(&format!("^(?:{a})$")).unwrap().is_match(url))
        };
        assert!(applies(&s[1], "https://www.example.org/x") && applies(&s[1], "https://docs.test/guide/1"));
        assert!(!applies(&s[1], "https://notexample.org/") && !applies(&s[1], "https://docs.test/"));
        assert!(s[1].css.contains("@media") && s[1].css.contains("padding: var(--pad)"), "nested blocks survive");
        assert!(s[1].css.starts_with(":root { --accent: #00ff00  body  x; --pad: 4px; }"), "{}", s[1].css);
        assert!(applies(&s[2], "https://x.wiki/a") && applies(&s[2], "https://www.google.com/"));
        assert!(s[2].css.contains("content: \"}\""), "a brace inside a string does not end the section");
    }

    #[test]
    fn uso_substitution_and_no_global() {
        let src = "/* ==UserStyle==\n@name u\n@preprocessor uso\n@var text w \"Width\" 10px\n==/UserStyle== */\n\
                   @-moz-document url(\"https://a.test/\") { div { width: /*[[w]]*/; } }";
        let m = meta::parse(src).unwrap();
        let s = compile(src, &m, &HashMap::new());
        assert_eq!(s.len(), 1, "only comments outside sections: no global sheet");
        assert_eq!(s[0].sites, ["https://a.test/"]);
        assert!(s[0].css.contains("width: 10px;"));
        assert!(applier(&[("p{}".into(), vec!["x".into()])]).contains(r#"[["p{}",["x"]]]"#));
    }
}
