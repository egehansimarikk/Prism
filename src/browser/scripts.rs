//! JavaScript injected into every tab, and the built-in start page.
//!
//! Messages to Rust go through `window.ipc.postMessage`. Pages can call that
//! too, so the shortcut and find bridges capture `postMessage` and
//! `JSON.stringify` at document start (before any page script runs) and sign
//! each message with a per-session token held only in a closure. The key
//! listener also ignores synthetic (`!isTrusted`) events.
//!
//! The New Tab page is Prism's own document (loaded with `load_html`, so its
//! origin is `about:blank`). Its customization panel talks to Rust with a
//! separate token that only that page knows, and Rust additionally checks
//! that the sending tab is showing the start page.

use serde::Serialize;

use crate::config::NewTabTheme;

/// Placeholder replaced with the session token.
const TOKEN: &str = "__PRISM_TOKEN__";

const PRELUDE: &str = r#"
  var __stringify = JSON.stringify;
  var __post = null;
  function __send(msg) {
    try {
      if (!__post && window.ipc && window.ipc.postMessage) __post = window.ipc.postMessage.bind(window.ipc);
      msg.token = "__PRISM_TOKEN__";
      if (__post) __post(__stringify(msg));
    } catch (e) {}
  }
  try { if (window.ipc && window.ipc.postMessage) __post = window.ipc.postMessage.bind(window.ipc); } catch (e) {}
"#;

const SHORTCUTS: &str = r#"
(function () {
  if (window.__prismKeys) return;
  Object.defineProperty(window, "__prismKeys", { value: true });
  __PRELUDE__
  var ctrlMap = {
    "t": "new-tab", "w": "close-tab", "l": "focus-omnibox", "r": "reload", "f": "find",
    "h": "history", "j": "downloads", ",": "settings", "=": "zoom-in", "+": "zoom-in",
    "-": "zoom-out", "0": "zoom-reset", "p": "print", "d": "bookmark-page"
  };
  var ctrlShiftMap = { "o": "bookmarks", "c": "container", "e": "extensions", "+": "zoom-in", "=": "zoom-in" };
  window.addEventListener("keydown", function (e) {
    if (!e.isTrusted) return;
    var k = (e.key || "").toLowerCase();
    var action = null;
    if ((e.ctrlKey || e.metaKey) && !e.altKey) {
      action = e.shiftKey ? ctrlShiftMap[k] : ctrlMap[k];
    } else if (e.altKey && !e.ctrlKey && k === "arrowleft") {
      action = "back";
    } else if (e.altKey && !e.ctrlKey && k === "arrowright") {
      action = "forward";
    } else if (k === "f5") {
      action = "reload";
    } else if (k === "escape") {
      __send({ type: "prism-shortcut", action: "escape" });
      return;
    }
    if (action) {
      e.preventDefault();
      e.stopPropagation();
      __send({ type: "prism-shortcut", action: action });
    }
  }, true);
  // A press anywhere in the page moves focus out of the browser chrome, so
  // Rust clears the omnibox's focus (and closes floating popovers).
  function pressed(e) { if (e.isTrusted) __send({ type: "prism-pointer" }); }
  if (window.PointerEvent) window.addEventListener("pointerdown", pressed, true);
  else window.addEventListener("mousedown", pressed, true);
})();
"#;

const FIND: &str = r#"
(function () {
  if (window.__prismFind) return;
  __PRELUDE__
  var idx = 0, lastQuery = "", total = 0;
  function count(q) {
    var text = ((document.body && document.body.innerText) || "").toLowerCase();
    var needle = q.toLowerCase(), n = 0, i = 0;
    while ((i = text.indexOf(needle, i)) !== -1) { n++; i += needle.length; }
    return n;
  }
  Object.defineProperty(window, "__prismFind", { value: function (q, backwards) {
    q = String(q || "");
    if (q !== lastQuery) {
      lastQuery = q;
      idx = 0;
      try { window.getSelection().removeAllRanges(); } catch (e) {}
      total = q ? count(q) : 0;
    }
    var found = false;
    if (q && total > 0) {
      found = window.find(q, false, !!backwards, true, false, false, false);
      if (found) idx = backwards ? (idx <= 1 ? total : idx - 1) : (idx >= total ? 1 : idx + 1);
    }
    __send({ type: "prism-find", current: found ? idx : 0, total: total });
  }});
  Object.defineProperty(window, "__prismFindClear", { value: function () {
    lastQuery = ""; idx = 0; total = 0;
    try { window.getSelection().removeAllRanges(); } catch (e) {}
  }});
})();
"#;

/// Advertises Do Not Track / Global Privacy Control to scripts. (WebKitGTK
/// offers no API to add the `DNT` request header to every request.)
pub const DO_NOT_TRACK: &str = r#"
(function () {
  try {
    Object.defineProperty(Navigator.prototype, "doNotTrack", { get: function () { return "1"; }, configurable: true });
    Object.defineProperty(Navigator.prototype, "globalPrivacyControl", { get: function () { return true; }, configurable: true });
  } catch (e) {}
})();
"#;

pub fn shortcuts(token: &str) -> String {
    SHORTCUTS.replace("__PRELUDE__", PRELUDE).replace(TOKEN, token)
}

pub fn find(token: &str) -> String {
    FIND.replace("__PRELUDE__", PRELUDE).replace(TOKEN, token)
}

/// Unguessable per-session token from the kernel RNG.
pub fn session_token() -> String {
    use std::io::Read as _;
    let mut bytes = [0u8; 16];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_err() {
        // Extremely unlikely; still unpredictable enough for a same-process guard.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            ^ (std::process::id() as u128) << 64;
        bytes = seed.to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Accent roles for one colour mode, as CSS hex colours (see `app/palette.rs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct PageAccent {
    pub primary: String,
    pub on_primary: String,
    pub primary_container: String,
    pub on_primary_container: String,
    pub secondary_container: String,
    pub on_secondary_container: String,
}

/// Everything about the New Tab page's look except the wallpaper image,
/// which is large and therefore sent separately.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NewTabLook {
    pub theme: NewTabTheme,
    pub dim: f32,
    /// Rows of shortcut tiles (1 or 2).
    pub rows: u8,
    pub weather_enabled: bool,
    pub weather_city: String,
    pub light: PageAccent,
    pub dark: PageAccent,
}

/// The Prism logo, inlined into the New Tab header.
const LOGO_SVG: &str = include_str!("../../assets/icons/prism.svg");

/// Serialise `value` for a `<script>` block: JSON with `<` escaped, so no
/// string (a search template, say) can close the script element.
fn script_json(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".into()).replace('<', "\\u003c")
}

/// Make already-serialised JSON safe inside a `<script>` block (see [`script_json`]).
fn script_safe(json: &str) -> String {
    json.replace('<', "\\u003c")
}

/// Fill `__KEY__` placeholders in one pass over `template`, so text inside a
/// substituted value is never itself treated as a placeholder.
pub(crate) fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let extra: usize = values.iter().map(|(_, v)| v.len()).sum();
    let mut out = String::with_capacity(template.len() + extra);
    let mut rest = template;
    loop {
        let next = values.iter().filter_map(|(k, v)| rest.find(k).map(|at| (at, *k, *v))).min_by_key(|(at, _, _)| *at);
        let Some((at, key, value)) = next else { break };
        out.push_str(&rest[..at]);
        out.push_str(value);
        rest = &rest[at + key.len()..];
    }
    out.push_str(rest);
    out
}

/// Built-in New Tab page. Searches go to the configured engine template.
/// `token` signs the customization messages it sends (see the module docs);
/// `wallpaper` is a `data:` URL of the user's background image, if any.
/// The default themes follow `prefers-color-scheme`, which WebKitGTK derives
/// from the GTK dark-theme preference Prism keeps in step with its own theme.
pub fn start_page(
    search_template: &str,
    look: &NewTabLook,
    wallpaper: Option<&str>,
    sites_json: &str,
    weather_json: &str,
    token: &str,
) -> String {
    fill(
        START_PAGE,
        &[
            ("__SEARCH_TEMPLATE__", &script_json(&search_template)),
            ("__LOOK__", &script_json(look)),
            ("__NT_TOKEN__", token),
            ("__LOGO__", LOGO_SVG),
            ("__WALLPAPER__", &script_json(&wallpaper)),
            ("__SITES__", &script_safe(sites_json)),
            ("__WEATHER__", &script_safe(weather_json)),
        ],
    )
}

/// Script that restyles an open New Tab page. The hook's name contains the
/// page token, so a web page cannot define it to receive these calls.
pub fn apply_look_script(token: &str, look: &NewTabLook) -> String {
    hook_script(token, "apply", &script_json(look))
}

/// Script that swaps (or with `None` removes) an open New Tab page's wallpaper.
pub fn set_wallpaper_script(token: &str, wallpaper: Option<&str>) -> String {
    hook_script(token, "wallpaper", &script_json(&wallpaper))
}

/// Script that calls `method` of an open New Tab page's hook with `json`
/// (already serialised; `<` is escaped here).
pub fn hook_script(token: &str, method: &str, json: &str) -> String {
    format!("(function(){{var f=window[\"__prismNT_{token}\"];if(f)f.{method}({});}})()", script_safe(json))
}

const START_PAGE: &str = include_str!("newtab.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_tokenised() {
        let t = session_token();
        assert_eq!(t.len(), 32);
        assert!(shortcuts(&t).contains(&t) && !shortcuts(&t).contains("__PRISM_TOKEN__"));
        assert!(find(&t).contains("prism-find") && !find(&t).contains("__PRELUDE__"));
        assert!(shortcuts(&t).contains("prism-pointer"));
        assert!(shortcuts(&t).contains(r#""e": "extensions""#), "Ctrl+Shift+E opens Extensions from a page");
    }

    fn look() -> NewTabLook {
        NewTabLook {
            theme: NewTabTheme::Midnight,
            dim: 0.4,
            rows: 2,
            weather_enabled: true,
            weather_city: "Denizli".into(),
            light: PageAccent::default(),
            dark: PageAccent::default(),
        }
    }

    #[test]
    fn start_page_is_filled_once_and_script_safe() {
        let sites = r#"{"tiles":[{"label":"</script><b>__NT_TOKEN__","url":"https://a.test/"}],"engine_icon":null}"#;
        let weather = r#"{"state":"ok","w":{"city":"</script>"}}"#;
        let html = start_page(
            "https://s/?q=%s&x=</script>__NT_TOKEN__",
            &look(),
            Some("data:image/png;base64,AAAA"),
            sites,
            weather,
            "tok123",
        );
        assert!(html.contains(r#""https://s/?q=%s&x=\u003c/script>__NT_TOKEN__""#), "user text is escaped and not re-filled");
        assert!(html.contains(r#"var token = "tok123";"#));
        assert!(html.contains(r#""theme":"midnight""#));
        assert!(html.contains(r#""rows":2"#) && html.contains(r#""weather_city":"Denizli""#));
        assert!(html.contains(r#""data:image/png;base64,AAAA""#));
        assert!(html.contains("<title>Prism</title>"), "the logo is inlined");
        assert!(html.contains(r#"\u003c/script>\u003cb>__NT_TOKEN__"#), "a page title cannot close the script");
        assert!(html.contains(r#""city":"\u003c/script>""#));
        for placeholder in ["__SEARCH_TEMPLATE__", "__LOOK__", "__WALLPAPER__", "__LOGO__", "__SITES__", "__WEATHER__"] {
            assert!(!html.contains(placeholder), "{placeholder} left in the page");
        }
        // Exactly one script block: nothing user-controlled ended it early.
        assert_eq!(html.matches("</script>").count(), 1);
        let bare = start_page("x", &look(), None, "[]", "null", "t");
        assert!(bare.contains("var wallpaper = null;") && bare.contains("var sites = [];") && bare.contains("var weather = null;"));
    }

    #[test]
    fn start_page_hooks_carry_the_token() {
        let apply = apply_look_script("abc", &look());
        assert!(apply.starts_with("(function(){var f=window[\"__prismNT_abc\"];"), "{apply}");
        assert!(set_wallpaper_script("abc", None).contains("f.wallpaper(null)"));
        assert_eq!(
            hook_script("abc", "sites", r#"{"a":"</script>"}"#),
            r#"(function(){var f=window["__prismNT_abc"];if(f)f.sites({"a":"\u003c/script>"});})()"#
        );
    }
}
