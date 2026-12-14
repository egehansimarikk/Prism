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
pub fn start_page(search_template: &str, look: &NewTabLook, wallpaper: Option<&str>, token: &str) -> String {
    fill(
        START_PAGE,
        &[
            ("__SEARCH_TEMPLATE__", &script_json(&search_template)),
            ("__LOOK__", &script_json(look)),
            ("__NT_TOKEN__", token),
            ("__LOGO__", LOGO_SVG),
            ("__WALLPAPER__", &script_json(&wallpaper)),
        ],
    )
}

/// Script that restyles an open New Tab page. The hook's name contains the
/// page token, so a web page cannot define it to receive these calls.
pub fn apply_look_script(token: &str, look: &NewTabLook) -> String {
    format!("(function(){{var f=window[\"__prismNT_{token}\"];if(f)f.apply({});}})()", script_json(look))
}

/// Script that swaps (or with `None` removes) an open New Tab page's wallpaper.
pub fn set_wallpaper_script(token: &str, wallpaper: Option<&str>) -> String {
    format!("(function(){{var f=window[\"__prismNT_{token}\"];if(f)f.wallpaper({});}})()", script_json(&wallpaper))
}

const START_PAGE: &str = r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>New Tab</title>
<meta name="color-scheme" content="dark light">
<style>
  /* Material You 3 roles. Accent roles (--lp, --dp, ...) are set from Rust. */
  :root {
    color-scheme: dark;
    --bg:#141218; --bg-image:none; --fg:#e6e0e9; --muted:#cac4d0; --outline:#938f99;
    --field:#2b2930; --field-hi:#36343b; --sheet:#211f26;
    --accent:var(--dp); --on-accent:var(--dop); --pc:var(--dpc);
    --tonal:var(--dsc); --on-tonal:var(--dosc);
    --dim:0.35; --wp:none;
    /* Swatch previews follow the colour scheme, never the active theme. */
    --sw-a:var(--dpc); --sw-b:var(--dsc); --sw-base:#1d1b20;
    --ease:cubic-bezier(.2,0,0,1);
    --elev1:0 1px 2px rgba(0,0,0,.30), 0 1px 3px 1px rgba(0,0,0,.15);
    --elev2:0 1px 2px rgba(0,0,0,.30), 0 2px 6px 2px rgba(0,0,0,.15);
    --elev3:0 4px 8px 3px rgba(0,0,0,.15), 0 1px 3px rgba(0,0,0,.30);
  }
  @media (prefers-color-scheme: light) {
    :root {
      color-scheme: light;
      --bg:#fef7ff; --fg:#1d1b20; --muted:#49454f; --outline:#79747e;
      --field:#ece6f0; --field-hi:#e6e0e9; --sheet:#f3edf7;
      --accent:var(--lp); --on-accent:var(--lop); --pc:var(--lpc);
      --tonal:var(--lsc); --on-tonal:var(--losc);
      --sw-a:var(--lpc); --sw-b:var(--lsc); --sw-base:#fef7ff;
    }
  }
  body[data-theme="tonal_gradient"] {
    --bg-image: radial-gradient(120% 90% at 8% 0%, var(--pc) 0%, transparent 62%),
                radial-gradient(90% 80% at 100% 100%, var(--tonal) 0%, transparent 58%);
  }
  body[data-theme="oled_black"] {
    color-scheme: dark;
    --bg:#000; --bg-image:none; --fg:#e6e0e9; --muted:#aaa4b0; --outline:#5d5a62;
    --field:#141316; --field-hi:#1f1d22; --sheet:#0e0d10;
    --accent:var(--dp); --on-accent:var(--dop); --tonal:#1d1b20; --on-tonal:#e6e0e9;
  }
  body[data-theme="midnight"] {
    color-scheme: dark;
    --bg:#080c26;
    --bg-image: radial-gradient(110% 80% at 85% 0%, #2c3580 0%, transparent 60%),
                linear-gradient(180deg, #10174a 0%, #060920 100%);
    --fg:#e1e3f8; --muted:#b7bcde; --outline:#6b72a6;
    --field:#1a2156; --field-hi:#242c68; --sheet:#121946;
    --accent:#bac3ff; --on-accent:#1a2a70; --tonal:#2b3374; --on-tonal:#dde1ff;
  }
  body[data-theme="forest_slate"] {
    color-scheme: dark;
    --bg:#0c1311;
    --bg-image: radial-gradient(100% 80% at 12% 0%, #24433b 0%, transparent 60%),
                linear-gradient(180deg, #16221f 0%, #0a0f0e 100%);
    --fg:#dde5e1; --muted:#b0bdb7; --outline:#6f817a;
    --field:#1c2a26; --field-hi:#263731; --sheet:#141f1c;
    --accent:#94d3bb; --on-accent:#003829; --tonal:#2b3e37; --on-tonal:#cfe9dd;
  }
  /* A wallpaper under a dim overlay: light text, translucent surfaces. */
  body.wp {
    color-scheme: dark;
    --fg:#fff; --muted:rgba(255,255,255,.88); --outline:rgba(255,255,255,.45);
    --field:rgba(30,28,36,.74); --field-hi:rgba(44,42,50,.86); --sheet:rgba(28,27,33,.94);
    --accent:var(--dp); --on-accent:var(--dop); --tonal:var(--dsc); --on-tonal:var(--dosc);
  }

  html, body { height:100%; margin:0; }
  body {
    background-color:var(--bg); background-image:var(--bg-image); background-attachment:fixed;
    color:var(--fg); font-family:system-ui,"Cantarell","Inter",sans-serif; overflow:hidden;
    transition: background-color .3s var(--ease), color .3s var(--ease);
  }
  #wall { position:fixed; inset:0; background:var(--wp) center/cover no-repeat; opacity:0; transition:opacity .4s var(--ease); }
  #wall::after { content:""; position:absolute; inset:0; background:#000; opacity:var(--dim); }
  body.wp #wall { opacity:1; }
  body.wp h1, body.wp .hint { text-shadow:0 1px 3px rgba(0,0,0,.6); }

  main { position:relative; height:100%; display:flex; flex-direction:column; align-items:center; justify-content:center; gap:28px; }
  header.brand { display:flex; align-items:center; gap:16px; }
  .logo svg { display:block; width:60px; height:60px; filter:drop-shadow(0 2px 6px rgba(0,0,0,.25)); }
  h1 { margin:0; font-weight:500; font-size:44px; letter-spacing:-0.5px; }

  /* Search: the same pill, caret, focus ring and placeholder as the omnibox. */
  form { width:min(640px, 86vw); }
  .field {
    position:relative; display:flex; align-items:center; gap:12px; height:56px; padding:0 20px 0 18px;
    box-sizing:border-box; border-radius:28px; background:var(--field); cursor:text;
    transition: background-color .12s var(--ease), box-shadow .12s var(--ease);
  }
  .field::before {
    content:""; position:absolute; inset:0; border-radius:inherit; background:var(--fg); opacity:0;
    pointer-events:none; transition:opacity .12s var(--ease);
  }
  .field:hover { box-shadow:var(--elev1); }
  .field:hover::before { opacity:.08; }
  .field:focus-within { background:var(--field-hi); box-shadow:inset 0 0 0 2px var(--accent); }
  .field:focus-within::before { opacity:0; }
  .field:focus-within:hover { box-shadow:inset 0 0 0 2px var(--accent), var(--elev1); }
  .field svg { flex:none; width:22px; height:22px; fill:var(--muted); }
  .field input {
    flex:1; min-width:0; height:100%; border:0; padding:0; margin:0; background:transparent; outline:none;
    font:inherit; font-size:16px; color:var(--fg); caret-color:var(--fg);
  }
  .field input::placeholder { color:var(--muted); opacity:1; }
  .field input::selection { background:color-mix(in srgb, var(--accent) 35%, transparent); color:var(--fg); }
  .hint { color:var(--muted); margin:0; font-size:14px; }

  /* Buttons */
  button { font:inherit; color:inherit; border:0; background:none; padding:0; cursor:pointer; }
  button:focus-visible { outline:2px solid var(--accent); outline-offset:2px; }
  .btn {
    position:relative; display:inline-flex; align-items:center; justify-content:center; gap:8px; height:40px;
    padding:0 20px; border-radius:20px; font-size:14px; font-weight:500; letter-spacing:.1px; overflow:hidden;
  }
  .btn::before { content:""; position:absolute; inset:0; background:currentColor; opacity:0; transition:opacity .12s; }
  .btn:hover::before { opacity:.08; }
  .btn:active::before { opacity:.12; }
  .btn svg { width:18px; height:18px; fill:currentColor; flex:none; }
  .btn.tonal { background:var(--tonal); color:var(--on-tonal); }
  .btn.text { color:var(--accent); padding:0 12px; }
  .btn:disabled { opacity:.38; cursor:default; }
  .btn:disabled::before { opacity:0; }

  /* "Customize": floating pill, bottom-right */
  #customize {
    position:fixed; right:24px; bottom:24px; padding:0 18px 0 14px; box-shadow:var(--elev1);
    transition: box-shadow .15s var(--ease), opacity .2s var(--ease), transform .2s var(--ease);
  }
  #customize:hover { box-shadow:var(--elev2); }
  body.sheet-open #customize { opacity:0; transform:scale(.92); pointer-events:none; }

  /* Customization side sheet */
  #scrim { position:fixed; inset:0; background:#000; opacity:0; pointer-events:none; transition:opacity .25s var(--ease); }
  body.sheet-open #scrim { opacity:.32; pointer-events:auto; }
  #sheet {
    position:fixed; top:12px; right:12px; bottom:12px; width:min(360px, calc(100vw - 24px)); box-sizing:border-box;
    display:flex; flex-direction:column; border-radius:28px; background:var(--sheet); color:var(--fg);
    box-shadow:var(--elev3); transform:translateX(calc(100% + 24px)); visibility:hidden;
    transition: transform .35s var(--ease), visibility 0s linear .35s;
    -webkit-backdrop-filter:blur(24px); backdrop-filter:blur(24px);
  }
  body.sheet-open #sheet { transform:none; visibility:visible; transition: transform .4s var(--ease), visibility 0s; }
  #sheet header { display:flex; align-items:center; justify-content:space-between; padding:20px 12px 8px 24px; }
  #sheet h2 { margin:0; font-size:22px; font-weight:400; }
  #sheet .content { overflow:auto; padding:4px 24px 24px; }
  #sheet h3 { margin:20px 0 12px; font-size:14px; font-weight:500; color:var(--muted); letter-spacing:.1px; }
  .icon-btn { position:relative; width:40px; height:40px; border-radius:20px; display:grid; place-items:center; overflow:hidden; }
  .icon-btn::before { content:""; position:absolute; inset:0; background:currentColor; opacity:0; transition:opacity .12s; }
  .icon-btn:hover::before { opacity:.08; }
  .icon-btn svg { width:24px; height:24px; fill:currentColor; }

  .swatches { display:grid; grid-template-columns:repeat(3, 1fr); gap:16px 8px; }
  .swatch { display:flex; flex-direction:column; align-items:center; gap:8px; font-size:12px; font-weight:500; color:var(--muted); text-align:center; }
  .swatch[hidden] { display:none; }
  .chip {
    position:relative; width:64px; height:64px; border-radius:20px; box-shadow:inset 0 0 0 1px rgba(127,127,127,.35);
    display:grid; place-items:center; transition:border-radius .2s var(--ease), box-shadow .2s var(--ease);
    background-size:cover; background-position:center;
  }
  .swatch:hover .chip { border-radius:24px; }
  .swatch[aria-pressed="true"] { color:var(--fg); }
  .swatch[aria-pressed="true"] .chip { border-radius:32px; box-shadow:0 0 0 3px var(--sheet), 0 0 0 5px var(--accent); }
  .chip svg { width:24px; height:24px; fill:#fff; opacity:0; transform:scale(.6); transition:opacity .15s, transform .2s var(--ease);
              filter:drop-shadow(0 1px 2px rgba(0,0,0,.6)); }
  .swatch[aria-pressed="true"] .chip svg { opacity:1; transform:none; }
  .sw-default { background:linear-gradient(135deg, #fef7ff 0 50%, #141218 50% 100%); }
  .sw-oled_black { background:#000; }
  .sw-tonal_gradient { background:radial-gradient(120% 120% at 0% 0%, var(--sw-a), transparent 70%), radial-gradient(120% 120% at 100% 100%, var(--sw-b), transparent 70%), var(--sw-base); }
  .sw-midnight { background:radial-gradient(110% 90% at 85% 0%, #2c3580, transparent 65%), linear-gradient(180deg, #10174a, #060920); }
  .sw-forest_slate { background:radial-gradient(110% 90% at 12% 0%, #24433b, transparent 65%), linear-gradient(180deg, #16221f, #0a0f0e); }
  .sw-custom_image { background-image:var(--wp); }

  .stack { display:flex; flex-direction:column; align-items:flex-start; gap:12px; }
  .slider-row { width:100%; display:flex; align-items:center; gap:12px; font-size:14px; }
  .slider-row[aria-disabled="true"] { opacity:.38; }
  .slider-row output { min-width:3.2em; text-align:right; color:var(--muted); font-variant-numeric:tabular-nums; }
  input[type=range] { -webkit-appearance:none; appearance:none; flex:1; height:20px; background:transparent; margin:0; cursor:pointer; }
  input[type=range]:disabled { cursor:default; }
  input[type=range]::-webkit-slider-runnable-track {
    height:6px; border-radius:3px;
    background:linear-gradient(to right, var(--accent) 0 var(--fill, 40%), color-mix(in srgb, var(--accent) 24%, transparent) var(--fill, 40%) 100%);
  }
  input[type=range]::-webkit-slider-thumb {
    -webkit-appearance:none; width:20px; height:20px; margin-top:-7px; border-radius:50%; background:var(--accent);
    box-shadow:var(--elev1);
  }
  input[type=range]:focus-visible { outline:none; }
  input[type=range]:focus-visible::-webkit-slider-thumb { box-shadow:0 0 0 6px color-mix(in srgb, var(--accent) 24%, transparent); }
  .note { margin:0; font-size:12px; color:var(--muted); }

  @media (prefers-reduced-motion: reduce) { *, *::before, *::after { transition:none !important; } }
</style></head>
<body data-theme="default">
<div id="wall"></div>
<main>
  <header class="brand"><span class="logo" aria-hidden="true">__LOGO__</span><h1>Prism</h1></header>
  <form id="f" role="search">
    <label class="field" id="field">
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M15.5 14h-.79l-.28-.27A6.47 6.47 0 0 0 16 9.5 6.5 6.5 0 1 0 9.5 16c1.61 0 3.09-.59 4.23-1.57l.27.28v.79l5 4.99L20.49 19zm-6 0C7.01 14 5 11.99 5 9.5S7.01 5 9.5 5 14 7.01 14 9.5 11.99 14 9.5 14"/></svg>
      <input id="q" type="search" placeholder="Search the web" autocomplete="off" spellcheck="false" aria-label="Search the web">
    </label>
  </form>
  <p class="hint">Ctrl+L address bar &middot; Ctrl+F find &middot; Ctrl+H history &middot; Ctrl+, settings</p>
</main>

<button id="customize" class="btn tonal" aria-haspopup="dialog" aria-controls="sheet">
  <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 22C6.49 22 2 17.51 2 12S6.49 2 12 2s10 4.04 10 9c0 3.31-2.69 6-6 6h-1.77c-.28 0-.5.22-.5.5 0 .12.05.23.13.33.41.47.64 1.06.64 1.67A2.5 2.5 0 0 1 12 22m0-18c-4.41 0-8 3.59-8 8s3.59 8 8 8c.28 0 .5-.22.5-.5a.54.54 0 0 0-.14-.35c-.41-.46-.63-1.05-.63-1.65a2.5 2.5 0 0 1 2.5-2.5H16c2.21 0 4-1.79 4-4 0-3.86-3.59-7-8-7"/><circle cx="6.5" cy="11.5" r="1.5"/><circle cx="9.5" cy="7.5" r="1.5"/><circle cx="14.5" cy="7.5" r="1.5"/><circle cx="17.5" cy="11.5" r="1.5"/></svg>
  Customize
</button>

<div id="scrim"></div>
<aside id="sheet" role="dialog" aria-modal="true" aria-labelledby="sheet-title" inert>
  <header>
    <h2 id="sheet-title">Customize New Tab</h2>
    <button class="icon-btn" id="close" aria-label="Close">
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M19 6.41 17.59 5 12 10.59 6.41 5 5 6.41 10.59 12 5 17.59 6.41 19 12 13.41 17.59 19 19 17.59 13.41 12z"/></svg>
    </button>
  </header>
  <div class="content">
    <h3>Theme</h3>
    <div class="swatches" id="swatches"></div>
    <h3>Background image</h3>
    <div class="stack">
      <button class="btn tonal" id="choose">
        <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M19 5v14H5V5zm0-2H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V5a2 2 0 0 0-2-2m-4.86 8.86-3 3.87L9 13.14 6 17h12z"/></svg>
        Choose Background Image&hellip;
      </button>
      <label class="slider-row" id="dim-row">
        <span>Dim</span>
        <input type="range" id="dim" min="0" max="0.85" step="0.01" aria-label="Background dim">
        <output id="dim-out" for="dim"></output>
      </label>
      <button class="btn text" id="reset">Reset Wallpaper</button>
      <p class="note">PNG, JPEG or WebP. Prism keeps its own copy of the image.</p>
    </div>
  </div>
</aside>

<script>
(function () {
  var template = __SEARCH_TEMPLATE__;
  var look = __LOOK__;
  var wallpaper = __WALLPAPER__;
  var token = "__NT_TOKEN__";
  var THEMES = [
    ["default", "Default Surface"], ["oled_black", "OLED Black"], ["tonal_gradient", "Tonal Gradient"],
    ["midnight", "Midnight Indigo"], ["forest_slate", "Forest Slate"], ["custom_image", "Your Image"]
  ];
  var root = document.documentElement, body = document.body;
  var $ = function (id) { return document.getElementById(id); };
  var input = $("q"), sheet = $("sheet"), dim = $("dim"), dimOut = $("dim-out");

  function send(msg) {
    msg.type = "prism-newtab";
    msg.token = token;
    try { window.ipc.postMessage(JSON.stringify(msg)); } catch (e) {}
  }

  // Search
  $("f").addEventListener("submit", function (e) {
    e.preventDefault();
    var q = input.value.trim();
    if (q) location.href = template.replace("%s", encodeURIComponent(q));
  });
  // Like the omnibox, a press anywhere on the pill puts the caret in the field.
  $("field").addEventListener("mousedown", function (e) {
    if (e.target !== input) { e.preventDefault(); input.focus(); }
  });

  // Theme swatches
  var check = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M9 16.17 4.83 12l-1.42 1.41L9 19 21 7l-1.41-1.41z"/></svg>';
  var swatches = THEMES.map(function (t) {
    var b = document.createElement("button");
    b.className = "swatch";
    b.dataset.theme = t[0];
    b.innerHTML = '<span class="chip sw-' + t[0] + '">' + check + "</span><span></span>";
    b.lastChild.textContent = t[1];
    b.addEventListener("click", function () {
      if (look.theme === t[0]) return;
      look.theme = t[0];
      render();
      send({ action: "theme", theme: t[0] });
    });
    $("swatches").appendChild(b);
    return b;
  });

  function accent(prefix, a) {
    var map = { p: a.primary, op: a.on_primary, pc: a.primary_container, opc: a.on_primary_container,
                sc: a.secondary_container, osc: a.on_secondary_container };
    for (var k in map) if (map[k]) root.style.setProperty("--" + prefix + k, map[k]);
  }

  function render() {
    accent("l", look.light);
    accent("d", look.dark);
    var custom = look.theme === "custom_image" && !!wallpaper;
    body.dataset.theme = look.theme === "custom_image" && !wallpaper ? "default" : look.theme;
    body.classList.toggle("wp", custom);
    root.style.setProperty("--dim", look.dim);
    dim.value = look.dim;
    dim.style.setProperty("--fill", (look.dim / 0.85 * 100) + "%");
    dimOut.textContent = Math.round(look.dim * 100) + "%";
    dim.disabled = !wallpaper;
    $("dim-row").setAttribute("aria-disabled", String(!wallpaper));
    $("reset").disabled = !wallpaper;
    swatches.forEach(function (b) {
      b.setAttribute("aria-pressed", String(b.dataset.theme === look.theme));
      if (b.dataset.theme === "custom_image") b.hidden = !wallpaper;
    });
  }

  function setWallpaper(url) {
    wallpaper = url || null;
    root.style.setProperty("--wp", wallpaper ? 'url("' + wallpaper + '")' : "none");
    render();
  }

  dim.addEventListener("input", function () {
    look.dim = Math.min(0.85, Math.max(0, parseFloat(dim.value) || 0));
    render();
  });
  dim.addEventListener("change", function () { send({ action: "dim", value: look.dim }); });
  $("choose").addEventListener("click", function () { send({ action: "choose-wallpaper" }); });
  $("reset").addEventListener("click", function () { send({ action: "reset-wallpaper" }); });

  // Side sheet
  function openSheet(open) {
    body.classList.toggle("sheet-open", open);
    if (open) { sheet.removeAttribute("inert"); $("close").focus(); }
    else { sheet.setAttribute("inert", ""); }
  }
  $("customize").addEventListener("click", function () { openSheet(true); });
  $("close").addEventListener("click", function () { openSheet(false); $("customize").focus(); });
  $("scrim").addEventListener("click", function () { openSheet(false); });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && body.classList.contains("sheet-open")) openSheet(false);
  });

  // Rust restyles open New Tab pages through this hook (see engine.rs).
  Object.defineProperty(window, "__prismNT_" + token, {
    value: Object.freeze({ apply: function (l) { look = l; render(); }, wallpaper: setWallpaper })
  });
  setWallpaper(wallpaper);
})();
</script></body></html>"#;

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
        NewTabLook { theme: NewTabTheme::Midnight, dim: 0.4, light: PageAccent::default(), dark: PageAccent::default() }
    }

    #[test]
    fn start_page_is_filled_once_and_script_safe() {
        let html = start_page("https://s/?q=%s&x=</script>__NT_TOKEN__", &look(), Some("data:image/png;base64,AAAA"), "tok123");
        assert!(html.contains(r#""https://s/?q=%s&x=\u003c/script>__NT_TOKEN__""#), "user text is escaped and not re-filled");
        assert!(html.contains(r#"var token = "tok123";"#));
        assert!(html.contains(r#""theme":"midnight""#));
        assert!(html.contains(r#""data:image/png;base64,AAAA""#));
        assert!(html.contains("<title>Prism</title>"), "the logo is inlined");
        for placeholder in ["__SEARCH_TEMPLATE__", "__LOOK__", "__WALLPAPER__", "__LOGO__"] {
            assert!(!html.contains(placeholder), "{placeholder} left in the page");
        }
        assert!(start_page("x", &look(), None, "t").contains("var wallpaper = null;"));
    }

    #[test]
    fn start_page_hooks_carry_the_token() {
        let apply = apply_look_script("abc", &look());
        assert!(apply.starts_with("(function(){var f=window[\"__prismNT_abc\"];"), "{apply}");
        assert!(set_wallpaper_script("abc", None).contains("f.wallpaper(null)"));
    }
}
