// Prism's script in every page. It runs in an isolated world: the page cannot
// see or call it. Messages to Prism go through __prismSend, answers arrive in
// __prismReceive.
(() => {
  "use strict";
  if (globalThis.__prism || !/^https?:$/.test(location.protocol)) return;
  const raw = globalThis.__prismSend;
  const top = window.top === window;
  const send = (t, data) => {
    try { raw(JSON.stringify({ t, top, url: location.href, ...data })); } catch { /* the page is going away */ }
  };
  const handlers = {};
  globalThis.__prismReceive = (json) => {
    const message = JSON.parse(json);
    if (message && handlers[message.t]) handlers[message.t](message);
  };
  const onReady = (fn) =>
    document.readyState === "loading" ? document.addEventListener("DOMContentLoaded", fn, { once: true }) : fn();

  // ---------------- Cosmetic filtering ----------------

  const sheet = new CSSStyleSheet();
  let exceptions = [];
  const attach = () => {
    if (!document.adoptedStyleSheets.includes(sheet)) document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
  };
  // One rule per selector: an invalid selector must not disable its neighbours.
  const hide = (selectors) => {
    for (const selector of selectors) {
      try { sheet.insertRule(`${selector}{display:none!important}`, sheet.cssRules.length); } catch { /* not supported here */ }
    }
  };
  const seen = new Set();
  const collect = (root, classes, ids) => {
    const visit = (el) => {
      if (el.id && !seen.has("#" + el.id)) { seen.add("#" + el.id); ids.push(el.id); }
      for (const c of el.classList) if (!seen.has("." + c)) { seen.add("." + c); classes.push(c); }
    };
    if (root.nodeType !== 1 && root.nodeType !== 9) return;
    if (root.nodeType === 1) visit(root);
    for (const el of root.querySelectorAll("[id],[class]")) visit(el);
  };
  let waiting = [];
  const flush = () => {
    const classes = [], ids = [];
    for (const root of waiting) if (root.isConnected) collect(root, classes, ids);
    waiting = [];
    if (classes.length || ids.length) send("names", { classes: classes.slice(0, 5000), ids: ids.slice(0, 5000), exceptions });
  };
  const watch = () => {
    waiting.push(document);
    flush();
    new MutationObserver((changes) => {
      const empty = waiting.length === 0;
      for (const change of changes) {
        if (change.type === "attributes") waiting.push(change.target);
        else for (const node of change.addedNodes) if (node.nodeType === 1) waiting.push(node);
      }
      if (empty && waiting.length) setTimeout(flush, 150);
    }).observe(document, { childList: true, subtree: true, attributes: true, attributeFilter: ["class", "id"] });
  };
  handlers.hello = (m) => {
    exceptions = m.cosmetic.exceptions;
    attach();
    hide(m.cosmetic.hide);
    for (const rule of m.cosmetic.style) {
      try { sheet.insertRule(rule, sheet.cssRules.length); } catch { /* not supported here */ }
    }
    if (m.cosmetic.generic) onReady(watch);
    if (m.reject) onReady(rejectCookies);
    if (m.autofill) onReady(watchLogins);
    // A page that replaces its style sheets list drops ours.
    onReady(attach);
    addEventListener("load", attach, { once: true });
  };
  handlers.hide = (m) => hide(m.selectors);

  // ---------------- Cookie banners ----------------

  const REJECT = [
    "#onetrust-reject-all-handler", "#CybotCookiebotDialogBodyButtonDecline", "#CybotCookiebotDialogBodyLevelButtonLevelOptinDeclineAll",
    "#didomi-notice-disagree-button", ".didomi-continue-without-agreeing", ".osano-cm-denyAll", ".osano-cm-deny", ".cmplz-deny",
    ".cky-btn-reject", ".cm-btn-decline", ".cn-decline", ".iubenda-cs-reject-btn", "#axeptio_btn_dismiss", "[data-tid='banner-decline']",
    "#hs-eu-decline-button", ".cc-btn.cc-deny", "#tarteaucitronAllDenied2", "#ccc-reject-settings", "#cookiescript_reject",
    "#shopify-pc__banner__btn-decline", "[data-hook='consent-banner-decline-all-button']", ".moove-gdpr-infobar-reject-btn",
    "[data-cookiefirst-action='reject']", "#sp-cc-rejectall-link", ".sp_choice_type_REJECT_ALL", ".sp_choice_type_13", "#truste-consent-required",
    ".fc-cta-do-not-consent", "[data-testid='uc-deny-all-button']", "#uc-btn-deny-banner", ".cookie-consent-reject", "#cookie-reject",
    "button[data-cky-tag='reject-button']", ".wt-cli-reject-btn", "#cookie_action_close_header_reject", ".t-declineAllButton",
    ".js-cookie-consent-reject", "[data-cc='reject-all']", "[data-role='necessary']", ".trustarc-declineall-btn",
  ];
  const PHRASES = new Set([
    "reject all", "reject", "decline", "decline all", "deny", "deny all", "refuse", "refuse all", "reject all cookies", "reject cookies",
    "decline cookies", "only necessary", "necessary only", "only necessary cookies", "necessary cookies only", "use necessary cookies only",
    "accept only necessary", "accept necessary cookies", "only essential", "essential only", "essential cookies only", "only essential cookies",
    "reject non-essential", "reject non-essential cookies", "reject optional cookies", "continue without accepting", "do not consent",
    "reject additional cookies", "i decline", "no, thanks", "strictly necessary only",
    "alle ablehnen", "ablehnen", "nur notwendige", "nur notwendige cookies", "nur erforderliche", "nur erforderliche cookies",
    "nur essenzielle cookies akzeptieren", "nur notwendige cookies akzeptieren", "alles ablehnen", "nur technisch notwendige",
    "tout refuser", "refuser", "refuser tout", "continuer sans accepter", "je refuse",
    "rechazar todo", "rechazar", "rechazar todas", "rechazarlas todas", "solo necesarias", "rechazar cookies",
    "rifiuta tutto", "rifiuta", "rifiuta tutti", "solo necessari", "continua senza accettare",
    "alles weigeren", "weigeren", "alleen noodzakelijke", "alles afwijzen", "alleen noodzakelijke cookies",
    "rejeitar tudo", "rejeitar", "recusar", "recusar tudo", "rejeitar todos", "apenas necessários",
    "odrzuć wszystkie", "odrzuć wszystko", "odrzuć", "tylko niezbędne",
    "tümünü reddet", "hepsini reddet", "reddet", "kabul etmiyorum", "yalnızca gerekli", "sadece gerekli", "yalnızca gerekli çerezler",
    "sadece zorunlu çerezler", "zorunlu çerezler", "yalnızca zorunlu çerezler", "tüm çerezleri reddet", "gerekli olmayanları reddet",
    "avvisa alla", "avvisa", "endast nödvändiga", "afvis alle", "afvis", "kun nødvendige", "avvis alle", "avslå alle", "hylkää kaikki",
    "odmítnout vše", "odmítnout", "отклонить все", "отклонить", "すべて拒否", "拒否する", "全部拒绝", "拒绝",
  ]);
  const ABOUT_COOKIES = /cookie|consent|gdpr|privacy|datenschutz|çerez|kişisel veri|confidentialité|privacidad|ciasteczk/i;
  const normal = (el) => (el.innerText || el.value || el.getAttribute("aria-label") || "").trim().replace(/\s+/g, " ").toLowerCase();

  // Would the element be on screen if our own rules did not hide its banner?
  const shown = (el) => el.getClientRects().length > 0 && getComputedStyle(el).visibility !== "hidden";
  const roots = () => {
    const out = [document];
    for (const id of ["usercentrics-root", "usercentrics-cmp-ui", "cmpwrapper", "axeptio_overlay"]) {
      const shadow = document.getElementById(id)?.shadowRoot;
      if (shadow) out.push(shadow);
    }
    return out;
  };
  const findReject = () => {
    for (const root of roots()) {
      for (const el of root.querySelectorAll(REJECT.join(","))) if (shown(el)) return el;
      for (const el of root.querySelectorAll("button,[role=button],input[type=button],input[type=submit],a")) {
        if (!PHRASES.has(normal(el)) || !shown(el)) continue;
        if (root !== document) return el;
        // Only inside something that floats above the page and talks about cookies.
        for (let box = el.parentElement, depth = 0; box && depth < 14; box = box.parentElement, depth++) {
          const position = getComputedStyle(box).position;
          const banner = position === "fixed" || position === "sticky" || /dialog/.test(box.getAttribute("role") || "") ||
            /cookie|consent|gdpr|cmp/i.test(box.id + " " + box.className);
          if (banner && ABOUT_COOKIES.test(box.innerText.slice(0, 4000))) return el;
        }
      }
    }
    return null;
  };
  let rejected = false;
  function rejectCookies() {
    const started = Date.now();
    const attempt = () => {
      if (rejected || Date.now() - started > 20000) return;
      sheet.disabled = true; // Measured and restored before the next frame is drawn.
      const button = findReject();
      sheet.disabled = false;
      if (button) {
        rejected = true;
        button.click();
        send("rejected");
        return;
      }
      setTimeout(attempt, Date.now() - started < 4000 ? 400 : 1500);
    };
    attempt();
  }

  // ---------------- Saved logins ----------------

  const visible = (el) => el.getClientRects().length > 0 && !el.disabled && getComputedStyle(el).visibility !== "hidden";
  const passwords = (root = document) => [...root.querySelectorAll("input[type=password]")].filter(visible);
  const NAMES = "input[type=text],input[type=email],input[type=tel],input:not([type])";
  const userField = (password) => {
    const scope = password.form || document;
    const fields = [...scope.querySelectorAll(NAMES)].filter(visible);
    return fields.find((f) => /username|email/.test(f.autocomplete)) ||
      fields.filter((f) => f.compareDocumentPosition(password) & Node.DOCUMENT_POSITION_FOLLOWING).pop() || null;
  };
  const isUserField = (el) => el instanceof HTMLInputElement && el.matches(NAMES) &&
    (/username|email/.test(el.autocomplete) || passwords(el.form || document).some((p) => userField(p) === el));
  let field = null;
  let lastUser = "";
  const snapshot = (form) => {
    const all = passwords(form || document).filter((p) => p.value);
    if (!all.length) {
      const user = [...(form || document).querySelectorAll("input[autocomplete*=username],input[type=email]")].find((u) => u.value);
      if (user) send("login-user", { username: user.value });
      return;
    }
    // Change-password forms: the new one is the last field.
    const password = all.find((p) => p.autocomplete === "new-password") || all[all.length - 1];
    const username = userField(all[0])?.value || lastUser;
    send("login-submit", { username, password: password.value });
  };
  function watchLogins() {
    addEventListener("focusin", (event) => {
      const el = event.target;
      if (!event.isTrusted || !(el instanceof HTMLInputElement)) return;
      if (el.type !== "password" && !isUserField(el)) return;
      field = el;
      const r = el.getBoundingClientRect();
      send("login-focus", { rect: [r.left, r.top, r.width, r.height] });
    }, true);
    addEventListener("focusout", (event) => { if (event.target === field) send("login-blur"); }, true);
    addEventListener("input", (event) => {
      if (event.isTrusted && event.target === field) send("login-blur");
      if (event.target instanceof HTMLInputElement && isUserField(event.target)) lastUser = event.target.value;
    }, true);
    addEventListener("submit", (event) => snapshot(event.target), true);
    addEventListener("keydown", (event) => {
      if (event.isTrusted && event.key === "Enter" && event.target instanceof HTMLInputElement) snapshot(event.target.form);
    }, true);
    // Pages without a <form>: any button press while a password is filled in.
    addEventListener("click", (event) => {
      const button = event.isTrusted && event.target.closest?.("button,[role=button],input[type=submit]");
      if (button && passwords(button.form || document).some((p) => p.value)) snapshot(button.form);
    }, true);
    let told = false;
    const look = () => {
      if (!told && passwords().length) { told = true; send("login-form"); }
    };
    look();
    new MutationObserver(look).observe(document.documentElement, { childList: true, subtree: true });
  }
  const type = (el, value) => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(el, value);
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };
  handlers.fill = (m) => {
    const password = field?.type === "password" ? field : passwords(field?.form || document)[0];
    const user = password ? userField(password) : field;
    if (user && m.username) { type(user, m.username); lastUser = m.username; }
    if (password) type(password, m.password);
  };

  // ---------------- Media ----------------

  let media = null;
  const can = { nexttrack: false, previoustrack: false, seekto: false };
  let last = "";
  // Actually producing sound or picture: not paused, not finished, and with data to play.
  const isPlaying = (el) => !el.paused && !el.ended && el.readyState >= 2;
  // A picture's address as http(s), or "" (`blob:` and `data:` cannot be fetched by Prism).
  const address = (src) => {
    if (!src) return "";
    try {
      const url = new URL(src, location.href);
      return /^https?:$/.test(url.protocol) ? url.href : "";
    } catch (_) {
      return "";
    }
  };
  // The player's own artwork, the largest of a type Prism can decode; the page's picture otherwise.
  const artworkOf = (el, meta) => {
    const side = (a) => Math.max(0, ...String(a.sizes || "").split(/\s+/).map((s) => parseInt(s, 10) || 0));
    const listed = Array.from(meta?.artwork ?? [])
      .map((a) => ({ url: address(a.src), side: side(a), odd: /avif|svg|gif/.test(a.type) }))
      .filter((a) => a.url)
      // Without sizes, the last entry is the largest by convention.
      .reverse()
      .sort((a, b) => a.odd - b.odd || b.side - a.side);
    // YouTube keeps the first page's `og:image` while moving between videos.
    const og = /(^|\.)youtube\.com$/.test(location.hostname) ? ""
      : document.querySelector('meta[property="og:image"]')?.content;
    return listed[0]?.url || address(el.poster) || address(og);
  };
  const report = () => {
    if (!media) return;
    const meta = navigator.mediaSession?.metadata;
    const cover = artworkOf(media, meta);
    const state = {
      playing: isPlaying(media), title: meta?.title || document.title, artist: meta?.artist || location.hostname,
      album: meta?.album || "", art: cover, page: location.href, position: media.currentTime || 0,
      duration: Number.isFinite(media.duration) ? media.duration : 0, live: media.duration === Infinity, next: can.nexttrack, previous: can.previoustrack,
      audible: !media.paused && !media.muted && media.volume > 0, gone: !media.isConnected && media.paused,
      volume: media.muted ? 0 : media.volume,
    };
    const key = JSON.stringify({ ...state, position: Math.round(state.position) });
    if (key !== last) { last = key; send("media", { state }); }
  };
  const worthShowing = (el) => !el.muted && (el.duration > 5 || !Number.isFinite(el.duration));
  for (const name of ["play", "playing", "pause", "ended", "volumechange", "seeked", "emptied", "durationchange", "loadedmetadata", "timeupdate"]) {
    document.addEventListener(name, (event) => {
      const el = event.target;
      if (!(el instanceof HTMLMediaElement)) return;
      if (el !== media && !el.paused && worthShowing(el)) media = el;
      if (el === media) report();
    }, true);
  }
  // Players that started before a listener could see them (or inside a swapped-out element):
  // adopt whichever <video>/<audio> is playing, so a single-page app is picked up too.
  const scan = () => {
    if (media && media.isConnected && !media.paused) return;
    for (const el of document.querySelectorAll("video,audio")) {
      if (isPlaying(el) && worthShowing(el)) { media = el; return; }
    }
  };
  // `mediaSession.metadata` changes without an event, often well after a page has moved to
  // another track, paused or not. Only what differs from the last report is sent.
  setInterval(() => { scan(); if (media) report(); }, 1000);
  // A document that goes away (not into the back/forward cache) must not leave a ghost player behind.
  addEventListener("pagehide", (event) => {
    if (media && !event.persisted) send("media", { state: { playing: false, title: "", artist: "", album: "", art: "", position: 0, duration: 0, next: false, previous: false, audible: false, gone: true, volume: 1 } });
  });
  // From `focus_hook.js`.
  document.addEventListener("__MEDIA_EVENT__-focus", () => send("focus"));
  document.addEventListener("__MEDIA_EVENT__-has", (event) => {
    const [, action, has] = /^(\w+)([+-])$/.exec(String(event.detail)) || [];
    if (action in can) { can[action] = has === "+"; report(); }
  });
  // The page's own handler first (it knows its playlist); the element otherwise.
  const viaPage = (detail) => {
    let handled = false;
    const did = () => { handled = true; };
    document.addEventListener("__MEDIA_EVENT__-did", did);
    document.dispatchEvent(new CustomEvent("__MEDIA_EVENT__-do", { detail }));
    document.removeEventListener("__MEDIA_EVENT__-did", did);
    return handled;
  };
  handlers.media = (m) => {
    if (m.do === "next" || m.do === "previous") { viaPage(m.do + "track"); return; }
    if (!media) return;
    const play = m.do === "play" || (m.do === "toggle" && media.paused);
    if (m.do === "volume") media.volume = Math.min(1, Math.max(0, m.to));
    else if (m.do === "seek") { if (!(can.seekto && viaPage("seekto:" + m.to))) media.currentTime = m.to; }
    else if (m.do === "stop") { media.pause(); media.currentTime = 0; }
    else if (play) { if (!viaPage("play")) media.play().catch(() => {}); }
    else if (m.do === "pause" || m.do === "toggle") { if (!viaPage("pause")) media.pause(); }
  };

  // ---------------- Reader ----------------

  const textLength = (el) => el.textContent.replace(/\s+/g, " ").trim().length;
  const SKIP = "script,style,noscript,nav,aside,footer,form,button,select,textarea,input,svg,canvas,template,iframe,[hidden],[aria-hidden=true],[role=navigation],[role=complementary]";
  const JUNK = /\b(comment|share|social|related|promo|newsletter|subscribe|advert|sponsor|sidebar|breadcrumb|cookie|popup|modal|toolbar|byline-actions)/i;
  const bestRoot = () => {
    const scores = new Map();
    for (const p of document.querySelectorAll("p,pre,blockquote")) {
      const length = textLength(p);
      if (length < 40 || p.closest(SKIP)) continue;
      const score = 1 + Math.min(length / 100, 4) + (p.textContent.match(/[,،、]/g) || []).length * 0.5;
      for (let el = p.parentElement, share = 1; el && el !== document.documentElement && share > 0.1; el = el.parentElement, share /= 2) {
        scores.set(el, (scores.get(el) || 0) + score * share);
      }
    }
    let best = null, most = 0;
    for (const [el, score] of scores) {
      const links = [...el.querySelectorAll("a")].reduce((n, a) => n + textLength(a), 0);
      const value = score * (1 - Math.min(links / (textLength(el) || 1), 0.9)) * (el.matches("article,main,[role=main],[itemprop=articleBody]") ? 1.4 : 1);
      if (value > most) { most = value; best = el; }
    }
    return best;
  };
  // Runs of text with their formatting; never HTML.
  const runs = (node, style, out) => {
    for (const child of node.childNodes) {
      if (child.nodeType === 3) {
        const text = child.data.replace(/\s+/g, " ");
        if (text) out.push({ ...style, text });
      } else if (child.nodeType === 1 && !child.matches(SKIP)) {
        const next = { ...style };
        if (child.matches("b,strong")) next.b = 1;
        if (child.matches("i,em,cite")) next.i = 1;
        if (child.matches("code,kbd,samp")) next.code = 1;
        if (child.matches("a[href]") && /^https?:/.test(child.href)) next.href = child.href;
        if (child.tagName === "BR") out.push({ text: "\n" });
        else runs(child, next, out);
      }
    }
    return out;
  };
  const picture = (img) => {
    const src = img.currentSrc || img.src || "";
    return /^https?:/.test(src) && (img.naturalWidth || img.width) > 120 ? { t: "img", src, alt: img.alt || "" } : null;
  };
  const blocks = (root, out) => {
    for (const el of root.children) {
      if (el.matches(SKIP) || JUNK.test(el.id + " " + (typeof el.className === "string" ? el.className : ""))) continue;
      const tag = el.tagName.toLowerCase();
      if (/^h[1-6]$/.test(tag)) out.push({ t: tag === "h1" ? "h2" : tag, runs: runs(el, {}, []) });
      else if (tag === "pre") out.push({ t: "pre", runs: [{ text: el.innerText }] });
      else if (tag === "ul" || tag === "ol") {
        const items = [...el.children].filter((li) => li.tagName === "LI").map((li) => runs(li, {}, []));
        if (items.length) out.push({ t: tag, items });
      } else if (tag === "blockquote") out.push({ t: "quote", runs: runs(el, {}, []) });
      else if (tag === "img") { const p = picture(el); if (p) out.push(p); }
      else if (tag === "figcaption") out.push({ t: "caption", runs: runs(el, {}, []) });
      else if (tag === "table") {
        const rows = [...el.rows].slice(0, 200).map((r) => [...r.cells].map((c) => runs(c, {}, [])));
        if (rows.length) out.push({ t: "table", rows });
      } else if (tag === "p" || !el.querySelector("p,div,section,article,ul,ol,pre,blockquote,figure,h1,h2,h3,h4,table")) {
        for (const img of el.querySelectorAll("img")) { const p = picture(img); if (p) out.push(p); }
        const text = runs(el, {}, []);
        if (text.some((r) => r.text.trim())) out.push({ t: "p", runs: text });
      } else blocks(el, out);
    }
    return out;
  };
  const meta = (...names) => {
    for (const n of names) {
      const value = document.querySelector(`meta[property="${n}"],meta[name="${n}"]`)?.content?.trim();
      if (value) return value;
    }
    return "";
  };
  const article = () => {
    const root = bestRoot();
    if (!root) return null;
    const content = blocks(root, []);
    const length = content.reduce((n, b) => n + (b.runs || []).reduce((m, r) => m + r.text.length, 0), 0);
    if (length < 250) return null;
    return {
      title: meta("og:title") || document.querySelector("h1")?.innerText.trim() || document.title, site: meta("og:site_name") || location.hostname,
      author: meta("author", "article:author").replace(/^https?:.*/, ""), published: meta("article:published_time", "date"),
      url: location.href, language: document.documentElement.lang, direction: getComputedStyle(root).direction, minutes: Math.max(1, Math.round(length / 1100)), content,
    };
  };

  // ---------------- Chrome Web Store ----------------

  const store = () => {
    const current = () => /^\/detail\/(?:[^/]+\/)?([a-p]{32})/.exec(location.pathname)?.[1];
    let installed = new Set();
    handlers.installed = (m) => { installed = new Set(m.ids); place(); };
    let own = null;
    const label = () => (installed.has(current()) ? "Remove from Prism" : "Add to Prism");
    const place = () => {
      const id = current();
      if (!id) { own?.remove(); own = null; return; }
      // The store's own button, whatever it currently says and in whatever language.
      const original = [...document.querySelectorAll("button")].find(
        (b) => b !== own && /\bchrome\b/i.test(b.textContent) && b.textContent.trim().length < 60,
      );
      if (!own) {
        own = document.createElement("button");
        own.type = "button";
        own.style.cssText = "background:#0b57d0;color:#fff;border:0;border-radius:20px;height:40px;padding:0 24px;font:500 14px Google Sans,Roboto,sans-serif;cursor:pointer;z-index:9999";
        own.addEventListener("click", (event) => {
          if (!event.isTrusted) return;
          const id = current();
          if (!id) return;
          send(installed.has(id) ? "store-remove" : "store-install", { id });
          own.textContent = "Working…";
          setTimeout(() => { own && (own.textContent = label()); }, 4000);
        });
      }
      if (own.textContent !== "Working…" && own.textContent !== label()) own.textContent = label();
      if (original && original.parentElement) {
        if (original.style.display !== "none") original.style.setProperty("display", "none", "important");
        if (own.parentElement !== original.parentElement) { own.style.position = "static"; original.parentElement.insertBefore(own, original); }
      } else if (!own.isConnected && document.body) {
        own.style.position = "fixed";
        own.style.right = "32px";
        own.style.top = "96px";
        document.body.append(own);
      }
    };
    onReady(() => {
      send("store");
      place();
      let queued = false;
      new MutationObserver(() => {
        if (queued) return;
        queued = true;
        setTimeout(() => { queued = false; place(); }, 200);
      }).observe(document.documentElement, { childList: true, subtree: true });
    });
  };
  if (top && location.hostname === "chromewebstore.google.com") store();

  // ---------------- Called by Prism ----------------

  Object.defineProperty(globalThis, "__prism", {
    value: Object.freeze({
      article,
      hasLogin: () => passwords().length > 0,
    }),
  });
  send("hello");
})();
