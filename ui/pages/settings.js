import { api, attempt, button, confirm, dialog, field, h, host, icon, row, show, toast, toggle } from "/common.js";
import { importer } from "/import.js";

let data = await api("settings");
const sections = {};

/** Save a change and redraw the section it belongs to. */
async function change(patch, ...redraw) {
  data = await api("settings/change", patch);
  for (const name of redraw) await drawSection(name);
}
const card = (...rows) => h("div", { class: "card" }, rows);
const choose = (label, options, value, onchange) => h("select", { "aria-label": label, onchange: (e) => attempt(() => onchange(e.target.value)) },
  options.map(([id, text]) => h("option", { value: id, selected: String(id) === String(value) }, text)));
const flag = (group, key, title, sub, ...redraw) => row(title, sub, toggle(title, data.config[group][key], (on) => change({ [group]: { [key]: on } }, ...redraw)));
const reloadNote = "Takes effect the next time Prism starts.";
const number = (value, min, max, label, onchange) => h("input", { type: "number", min, max, value, "aria-label": label, onchange: (e) => {
  const n = Math.min(max, Math.max(min, Math.round(Number(e.target.value)) || min));
  e.target.value = n;
  attempt(() => onchange(n));
} });

// ---------------- General ----------------

function general() {
  const { general: g, downloads: d, tabs } = data.config;
  const timeout = number(tabs.tab_sleep_timeout_minutes, 1, 1440, "Idle timeout in minutes", (n) => change({ tabs: { tab_sleep_timeout_minutes: n } }));
  timeout.disabled = !tabs.tab_sleep_enabled;
  const custom = data.engines.length;
  const engine = data.engines.findIndex((e) => e.url === g.search_engine_url);
  const home = h("input", { type: "text", value: g.homepage_url, placeholder: "example.com", "aria-label": "Home page", onchange: (e) => attempt(() => change({ general: { homepage_url: e.target.value.trim() } })) });
  const askEngine = async () => {
    const name = h("input", { type: "text", value: engine < 0 ? g.search_engine_name : "", required: true });
    const url = h("input", { type: "url", value: engine < 0 ? g.search_engine_url : "", required: true, placeholder: "https://example.com/search?q=%s" });
    await dialog("Other search engine", [field("Name", name), field("Address, with %s where the search goes", url)], "Save", () => {
      if (!url.value.includes("%s")) throw new Error("The address needs a %s.");
      return change({ general: { search_engine_name: name.value, search_engine_url: url.value } });
    });
    await drawSection("general");
  };
  return [card(
    row("Search engine", engine < 0 ? g.search_engine_name : null, choose("Search engine", [...data.engines.map((e, i) => [i, e.name]), [custom, "Other…"]], engine < 0 ? custom : engine, (i) =>
      (Number(i) === custom ? askEngine() : change({ general: { search_engine_name: data.engines[i].name, search_engine_url: data.engines[i].url } }, "general")))),
    flag("general", "close_window_with_last_tab", "Close window when closing the last tab", "When off, closing the last tab opens a New Tab page instead."),
    flag("general", "restore_session_on_startup", "Restore previous session on startup", "Reopen tabs and windows from your last session when Prism starts.", "general"),
    !g.restore_session_on_startup && row("When Prism starts", null, choose("When Prism starts", [["new_tab", "Open the New Tab page"], ["custom", "Open the home page"]], g.startup_mode === "custom" ? "custom" : "new_tab", (v) => change({ general: { startup_mode: v } }, "general"))),
    row("Home page", "Empty means the New Tab page.", home),
    flag("general", "show_home_button", "Home button", "Show it in the toolbar."),
    flag("general", "show_bookmarks_bar", "Bookmarks bar", "Ctrl+Shift+B shows and hides it."),
    row("Default browser", data.default ? "Links from other apps open in Prism." : "Another browser opens links from other apps.", !data.default && button("Make default", async () => { data = await api("settings/default-browser"); await drawSection("general"); }))),
  h("h2", {}, "Downloads"), card(
    row("Download folder", d.download_dir, button("Change…", async () => { data = await api("settings/download-folder"); await drawSection("general"); })),
    flag("downloads", "ask_where_to_save", "Ask where to save each file"),
    row("Connections per file", "Large files are fetched in this many parts at once, if the server allows it.", number(d.segments, 1, 16, "Connections per file", (n) => change({ downloads: { segments: n } }))),
    row("Large files at once", "Further ones wait for their turn.", number(d.max_active, 1, 10, "Large files at once", (n) => change({ downloads: { max_active: n } })))),
  h("h2", {}, "Performance"), card(
    flag("tabs", "tab_sleep_enabled", "Put unused tabs to sleep", "Frees their memory. They load again when you return.", "general"),
    row("Sleep after (minutes)", "Choose 1–1,440 minutes. Pinned tabs and tabs playing audio stay awake.", timeout),
    flag("engine", "hardware_acceleration", "Use the graphics card", reloadNote)),
  h("h2", {}, "Protected content"), widevine(),
  h("h2", {}, "H.264 and AAC"), codecs()];
}

/** Whether DRM-protected video and music can play, and with which module. */
function widevine() {
  const { active, found, badPath } = data.widevine;
  const changed = found?.path !== active?.path || found?.version !== active?.version;
  // Ask Chromium itself: a local CEF build can have the codecs the stock one lacks.
  const h264 = document.createElement("video").canPlayType('video/mp4; codecs="avc1.42E01E"') !== "";
  const status = active ? `Version ${active.version} in ${active.path}.` : found ? "Found, not loaded yet."
    : "Not found. Prism downloads it a few minutes after starting; restart afterwards.";
  const path = h("input", { type: "text", value: data.config.engine.widevine_path, placeholder: "Found automatically", "aria-label": "Widevine folder",
    onchange: (e) => attempt(() => change({ engine: { widevine_path: e.target.value } }, "general")) });
  // Name the folder only when the next start would load from another one.
  const next = changed && found && `version ${found.version}${found.path === active?.path ? "" : ` in ${found.path}`}`;
  return card(
    row("Widevine", next ? `${status} Restart Prism to use ${next}.` : status),
    row("Widevine folder", badPath ? "There is no Widevine module in this folder." : "Only needed for a copy Prism does not find. " + reloadNote, path),
    row("Limits", (h264 ? "" : "This build has no H.264 or AAC, so media that needs them cannot play. ") + "Some services refuse browsers they have not certified."));
}

const megabytes = (bytes) => `${Math.round(bytes / 1048576)} MB`;

/**
 * The stock Chromium in Prism's packages cannot play H.264 or AAC. A runtime that can is
 * downloaded when the user asks, from a fixed host, and used from the next start on.
 * The card redraws itself while the download runs.
 */
function codecs() {
  const box = h("div", { class: "card" });
  let state = data.runtime;
  let timer;
  // Why the server's offer could not be read; stays on the card, unlike a toast.
  let checkError = "";
  const set = (next) => { state = next; draw(); };
  const call = (name, body) => async () => set(await api(name, body));
  const watch = () => {
    clearTimeout(timer);
    // Checked when the timer fires: the card is not on the page yet while it is first drawn.
    if (state.job.running) timer = setTimeout(() => box.isConnected && attempt(async () => set(await api("runtime"))), 500);
  };

  const download = async () => {
    checkError = "";
    let offer;
    try { offer = await api("runtime/check"); } catch (error) { checkError = error.message; draw(); return; }
    const note = h("p", {}, `Prism downloads Chromium ${offer.version.split("+")[0]} with H.264 and AAC (${megabytes(offer.size)}) from ${state.host}. `,
      "The file is checked against the checksum in the server's manifest before anything is installed. It is used only if you keep it turned on, and you can remove it at any time.");
    if (await dialog("Download the runtime?", note, "Download", () => api("runtime/install").then(set))) watch();
  };
  const restart = button("Restart Prism", async () => { await api("runtime/restart"); toast("Restarting…"); }, "primary");

  const draw = () => {
    const { installed, enabled, active, failure, job, supported } = state;
    // Ask Chromium itself, so the card never claims more than the engine can do.
    const plays = document.createElement("video").canPlayType('video/mp4; codecs="avc1.42E01E, mp4a.40.2"') !== "";
    const rows = [];
    if (!supported) {
      rows.push(row("H.264 and AAC", "There is no prebuilt runtime for this system."));
    } else if (job.running) {
      const text = { manifest: "Looking for the runtime…", download: `Downloading… ${megabytes(job.done)} of ${megabytes(job.total)}`, unpack: "Unpacking…", check: "Checking that it starts…" }[job.phase] ?? "Working…";
      rows.push(row("Getting the runtime", text,
        h("progress", { style: "width:160px", max: job.total || 1, value: job.phase === "download" ? job.done : job.phase === "manifest" ? undefined : job.total }),
        button("Cancel", call("runtime/cancel"), "text")));
    } else if (installed && active && plays) {
      rows.push(row("H.264 and AAC play", `Using the downloaded Chromium ${installed.version.split("+")[0]}.`, button("Turn off", call("runtime/enable", { on: false }), "text")));
    } else if (installed && enabled) {
      rows.push(row("Downloaded and on", "Restart Prism to play H.264 and AAC.", restart, button("Turn off", call("runtime/enable", { on: false }), "text")));
    } else if (installed) {
      rows.push(row("Downloaded, turned off", `Chromium ${installed.version.split("+")[0]}. Turn it on to play H.264 and AAC.`, button("Turn on", call("runtime/enable", { on: true }), "primary")));
    } else {
      rows.push(row(plays ? "H.264 and AAC play" : "H.264 and AAC do not play",
        plays ? "This Prism was built with them." : "This Prism plays VP9, AV1, Opus, FLAC and MP3. Many sites also use H.264 and AAC; Prism can download a Chromium that plays them.",
        !plays && button("Download…", download, "primary")));
    }
    if (installed && !job.running) rows.push(row("Remove the download", "Frees its disk space. Prism goes back to the Chromium it came with at the next start.",
      button("Remove", async () => { if (await confirm("Remove the downloaded runtime?", "H.264 and AAC stop playing after the next start.", "Remove")) set(await api("runtime/remove")); }, "text danger")));
    const problem = checkError || (job.phase === "failed" && job.error);
    if (problem && !job.running) rows.push(row("The download did not work", h("span", { class: "error" }, problem), button("Try again", download, "text")));
    if (failure && !job.running) rows.push(row("Prism went back to its own Chromium", failure));
    box.replaceChildren(...rows);
    watch();
  };
  draw();
  return box;
}

function appearance() {
  const a = data.config.appearance;
  const accent = a.accent_hex.toUpperCase();
  return card(
    row("Theme", null, choose("Theme", [["system", "Same as the desktop"], ["dark", "Dark"], ["light", "Light"]], a.theme_mode, (v) => change({ appearance: { theme_mode: v } }))),
    row("Colour", null, h("div", { class: "swatches" },
      data.accents.map((hex) => h("button", { class: "swatch", type: "button", "aria-label": hex, "aria-pressed": String(hex.toUpperCase() === accent), style: `background:${hex}`, onclick: () => attempt(() => recolor(hex)) })),
      h("input", { type: "color", value: a.accent_hex.toLowerCase(), "aria-label": "Own colour", title: "Own colour", onchange: (e) => attempt(() => recolor(e.target.value)) }))),
    row("Page zoom", "For sites without their own zoom.", choose("Page zoom", data.zooms.map((z) => [z, Math.round(z * 100) + "%"]), a.default_zoom, (v) => change({ appearance: { default_zoom: Number(v) } }))),
    flag("appearance", "vertical_tabs", "Tabs at the side", "A list with search instead of a strip at the top."),
    flag("appearance", "compact_tabs", "Compact tabs"),
    flag("appearance", "system_title_bar", "System title bar", "Use the window system's title bar instead of the buttons in the tab bar."));
}

async function recolor(hex) {
  await change({ appearance: { accent_hex: hex } }, "appearance");
  const link = document.querySelector('link[href^="/accent.css"]');
  link.href = "/accent.css?" + Date.now();
}

// ---------------- Privacy ----------------

const PERMISSIONS = { shield: "Ad blocking", cookies: "Cookies", camera: "Camera", microphone: "Microphone", notifications: "Notifications", popups: "Pop-ups", location: "Location", javascript: "JavaScript", zoom: "Zoom", never_save_passwords: "Never save passwords" };

async function privacy() {
  const p = data.config.privacy;
  const sites = await api("sites");
  const custom = h("textarea", { value: p.custom_filters, spellcheck: "false", "aria-label": "Own filters", placeholder: "||ads.example.com^\nexample.com##.banner" });
  const clear = async () => {
    const boxes = [["history", "History"], ["cookies", "Cookies (signs you out everywhere, whatever the period)"], ["cache", "Cached files"], ["downloads", "List of downloads"]]
      .map(([id, label]) => [id, label, h("input", { type: "checkbox", checked: id !== "downloads" })]);
    const since = h("select", {}, [[1, "Last hour"], [24, "Last day"], [168, "Last week"], [0, "Everything"]].map(([v, text]) => h("option", { value: v }, text)));
    const done = await dialog("Clear browsing data", [field("Period", since), boxes.map(([, label, box]) => h("label", { class: "check" }, box, label))], "Clear", () =>
      api("settings/clear", { hours: Number(since.value), ...Object.fromEntries(boxes.map(([id, , box]) => [id, box.checked])) }), { danger: true });
    if (done) toast("Browsing data cleared.");
  };
  return [card(
    flag("privacy", "adblock_enabled", "Block ads and trackers", `${data.blocked.toLocaleString()} requests blocked so far.`),
    flag("privacy", "reject_cookie_banners", "Reject cookie banners", "Answers “reject all”, and hides banners without that choice."),
    flag("privacy", "https_upgrade", "Prefer secure connections", "Tries https first."),
    flag("privacy", "block_third_party_cookies", "Block third-party cookies", "Some sign-in buttons need them."),
    flag("privacy", "do_not_track", "Ask sites not to track me", "Sends Do Not Track and Global Privacy Control."),
    flag("privacy", "clear_on_exit", "Forget everything on exit", "History, cookies and site data are deleted when Prism closes."),
    row("Clear browsing data", null, button("Clear…", clear))),
  h("details", {}, h("summary", {}, "Filter lists"), card(
    data.lists.map((list) => row(list.title, null, toggle(list.title, list.on, (on) => change({ privacy: { lists: { [list.id]: on } } })))),
    row("Update now", "Lists also update by themselves.", button("Update", async () => toast((await api("settings/update-lists")).changed ? "Filter lists updated." : "The lists are already current.")))),
    h("div", { class: "card", style: "margin-top:12px;padding:16px 20px;display:grid;gap:12px" }, h("h3", {}, "Own filters"), custom,
      h("div", {}, button("Save filters", async () => { await change({ privacy: { custom_filters: custom.value } }); toast("Filters saved."); })))),
  h("details", {}, h("summary", {}, `Site permissions (${sites.length})`), card(sites.length ? sites.map((s) => row(s.host, `${PERMISSIONS[s.key] ?? s.key}: ${s.value}`,
    button("Reset", async () => { await api("sites/set", { host: s.host, key: s.key, value: null }); await drawSection("privacy"); }, "text"))) : h("p", { class: "empty" }, "Sites use the standard permissions."))),
  ];
}

// ---------------- Passwords ----------------

async function passwords() {
  const state = await api("passwords");
  const settings = [flag("passwords", "offer_to_save", "Offer to save passwords"), flag("passwords", "autofill", "Fill in saved passwords", "One click on the suggestion under the field.")];
  const askMaster = async () => {
    const first = h("input", { type: "password", autocomplete: "new-password" });
    const second = h("input", { type: "password", autocomplete: "new-password" });
    const done = await dialog(state.master ? "Change the master password" : "Set a master password", [
      h("p", { class: "muted" }, "Prism asks for it once after every start. It cannot be recovered." + (state.master ? " Leave both fields empty to remove it." : "")), field("Master password", first), field("Again", second)], "Save", async () => {
      if (first.value !== second.value) throw new Error("The passwords are not the same.");
      if (!first.value && !state.master) throw new Error("Enter a password.");
      if (first.value && first.value.length < 6) throw new Error("Use at least 6 characters.");
      await api("passwords/master", { password: first.value });
    });
    if (done) await drawSection("passwords");
  };
  if (state.locked) {
    const password = h("input", { type: "password", "aria-label": "Master password", autocomplete: "off" });
    return card(h("form", { class: "row", onsubmit: (e) => { e.preventDefault(); attempt(async () => { await api("passwords/unlock", { password: password.value }); await drawSection("passwords"); }); } },
      h("div", { class: "grow" }, "Your passwords are locked."), password, h("button", { class: "btn primary" }, "Unlock")), settings);
  }
  const edit = async (account) => {
    const site = h("input", { type: "url", value: account?.origin ?? "", placeholder: "https://example.com", required: true });
    const user = h("input", { type: "text", value: account?.username ?? "", autocomplete: "off" });
    const secret = h("input", { type: "password", value: account ? (await api("passwords/reveal", { id: account.id })).password : "", autocomplete: "new-password", required: true });
    const visible = h("label", { class: "check" }, h("input", { type: "checkbox", onchange: (e) => { secret.type = e.target.checked ? "text" : "password"; } }), "Show password");
    const done = await dialog(account ? host(account.origin) : "Add password", [field("Site", site), field("User name", user), field("Password", secret), visible], "Save", async () => {
      const next = new URL(site.value).origin;
      await api("passwords/save", { site: site.value, username: user.value, password: secret.value });
      // Saving under another site or name adds an account; drop the one it replaces.
      if (account && (next !== account.origin || user.value !== account.username)) await api("passwords/delete", { id: account.id });
    });
    if (done) await drawSection("passwords");
  };
  const filter = h("input", { type: "search", placeholder: "Search passwords", "aria-label": "Search passwords", oninput: () => drawList() });
  const list = h("div");
  const drawList = () => {
    const wanted = filter.value.toLowerCase();
    const found = state.accounts.filter((a) => (a.origin + " " + a.username).toLowerCase().includes(wanted));
    list.replaceChildren(...found.slice(0, 300).map((a) => h("div", { class: "row line" }, icon(a.origin), h("div", { class: "grow" }, h("div", { class: "title" }, host(a.origin)), h("div", { class: "sub" }, a.username || "no user name")),
      button("Copy", async () => { await api("passwords/copy", { id: a.id }); toast("Password copied."); }, "text"), button("Edit", () => edit(a), "text"),
      button("Delete", async () => { if (await confirm("Delete this password?", `${host(a.origin)}, ${a.username || "no user name"}`, "Delete")) { await api("passwords/delete", { id: a.id }); await drawSection("passwords"); } }, "text danger"))),
    ...(found.length ? (found.length > 300 ? [h("p", { class: "empty" }, "Search to see the others.")] : []) : [h("p", { class: "empty" }, state.accounts.length ? "Nothing matches." : "No saved passwords.")]));
  };
  drawList();
  return [card(settings, row("Master password", state.master ? "Set." : "Optional. Your passwords are already encrypted with a key from the desktop's keyring.",
    state.master && button("Lock now", async () => { await api("passwords/lock"); await drawSection("passwords"); }, "text"), button(state.master ? "Change…" : "Set…", askMaster))),
  h("div", { class: "top", style: "margin:20px 0 12px" }, h("h3", { style: "flex:1" }, `${state.accounts.length} saved`), filter, button("Add…", () => edit(null))), card(list)];
}

// ---------------- Profiles and backup ----------------

async function profiles() {
  const state = await api("profiles");
  const edit = async (profile) => {
    let avatar = profile?.avatar ?? state.avatars[0], color = profile?.color ?? state.colors[0];
    const name = h("input", { type: "text", value: profile?.name ?? "", maxlength: 40, required: true });
    const pick = (items, get, set, look) => {
      const box = h("div", { class: "swatches" });
      const draw = () => box.replaceChildren(...items.map((item) => h("button", { type: "button", class: "swatch", "aria-label": item, "aria-pressed": String(item === get()), onclick: () => { set(item); draw(); }, ...look(item) }, look(item).text)));
      draw();
      return box;
    };
    let changed = false, image = profile?.image ?? null;
    const preview = h("span", { class: "avatar big" });
    const drawPreview = () => {
      preview.style.background = image ? `center / cover url(${image})` : color;
      preview.textContent = image ? "" : avatar;
    };
    const buttons = h("div", { class: "swatches" });
    const drawButtons = () => buttons.replaceChildren(
      button("Choose Custom Image…", async () => {
        const fresh = (await api("profiles/avatar", { id: profile.id })).profiles.find((p) => p.id === profile.id);
        if (fresh?.image !== image) changed = true;
        image = fresh?.image ?? null; drawPreview(); drawButtons();
      }, "text"),
      image && button("Reset Avatar", async () => {
        await api("profiles/avatar-reset", { id: profile.id });
        changed = true; image = null; drawPreview(); drawButtons();
      }, "text"));
    drawPreview();
    if (profile) drawButtons();
    const done = await dialog(profile ? "Edit profile" : "New profile", [field("Name", name),
      profile && h("div", { class: "row" }, preview, buttons),
      pick(state.avatars, () => avatar, (v) => { avatar = v; }, (item) => ({ text: item })),
      pick(state.colors, () => color, (v) => { color = v; }, (item) => ({ style: `background:${item}` }))], "Save",
    () => api(profile ? "profiles/update" : "profiles/create", { id: profile?.id, name: name.value, avatar, color }));
    if (done || changed) await drawSection("profiles");
  };
  return [card(state.profiles.map((p) => h("div", { class: "row" },
    h("span", { class: "avatar", style: p.image ? `background:center / cover url(${p.image})` : `background:${p.color}` }, p.image ? "" : p.avatar), h("div", { class: "grow" }, h("div", { class: "title" }, p.name), h("div", { class: "sub" }, p.current ? "This window" : p.open ? "Open" : "")),
    !p.current && button("Open", () => api("profiles/open", { id: p.id })), button("Edit", () => edit(p), "text"),
    !p.current && !p.default && button("Delete", async () => {
      if (await confirm(`Delete ${p.name}?`, "Its bookmarks, history, passwords, extensions and sign-ins are deleted. This cannot be undone.", "Delete profile")) { await api("profiles/delete", { id: p.id }); await drawSection("profiles"); }
    }, "text danger"))), h("div", { class: "row" }, button("New profile…", () => edit(null)))),
  h("h2", {}, "Backup"), card(
    row("Export this profile", "Bookmarks, history, passwords, settings and pinned tabs in one encrypted file.", button("Export…", async () => {
      const first = h("input", { type: "password", autocomplete: "new-password", required: true }), second = h("input", { type: "password", autocomplete: "new-password", required: true });
      await dialog("Export profile", [h("p", { class: "muted" }, "Without this password the file cannot be opened."), field("Password, at least 8 characters", first), field("Again", second)], "Choose a place…", async () => {
        if (first.value !== second.value) throw new Error("The passwords are not the same.");
        const result = await api("backup/export", { password: first.value });
        if (result.canceled) return false;
        toast("Saved " + result.path);
      });
    })),
    row("Import a backup", "Opens as a new profile; nothing here is changed.", button("Import…", async () => {
      const password = h("input", { type: "password", autocomplete: "off", required: true });
      const done = await dialog("Import a backup", field("Password of the backup", password), "Choose the file…", async () => {
        const result = await api("backup/import", { password: password.value });
        if (result.canceled) return false;
        toast(`${result.name} was added.`);
      });
      if (done) await drawSection("profiles");
    })))];
}

// ---------------- About ----------------

// ---------------- Certificates ----------------

/** Certificate authorities in the user's NSS database (~/.pki/nssdb), shared with other Chromium browsers. */
async function certificates() {
  const { status, certificates: list, trust } = await api("certificates");
  const restart = "Restart Prism for the change to take effect on open sites. Other Chromium browsers using the same database see it too.";
  if (!status.available) {
    const help = `Managing certificates needs “certutil”. Install the package ${status.package}, then reopen this page.`;
    if (!status.installable) return card(row("Certificate tool missing", help));
    return card(row("Certificate tool missing", `Managing certificates needs “certutil”, from the package ${status.package}. Installing asks for your password.`, button("Install", () => attempt(async () => {
      await api("certificates/install-tool");
      toast("Installed.");
      await drawSection("certificates");
    }), "primary")));
  }
  const imported = row("Import a certificate", `A .crt, .pem or .cer file, for example from a school or company network. It is trusted to identify websites (${trust}).`, button("Import…", () => attempt(async () => {
    const result = await api("certificates/import");
    if (result.canceled) return;
    toast(`Added ${result.added.join(", ")}. ${restart}`);
    await drawSection("certificates");
  }), "primary"));
  const rows = list.map((c) => h("div", { class: "row" },
    h("div", { class: "grow" }, h("div", { class: "title" }, c.nickname),
      h("div", { class: "sub" }, [c.subject, c.expires && `expires ${c.expires}`].filter(Boolean).join(" · ")),
      c.sha256 && h("div", { class: "sub", style: "font-family:monospace;word-break:break-all" }, "SHA-256 " + c.sha256)),
    button("Remove", async () => {
      if (await confirm(`Remove ${c.nickname}?`, "Sites that rely on it stop being trusted. " + restart, "Remove")) {
        await api("certificates/remove", { nickname: c.nickname });
        toast("Removed. Restart Prism for the change to take effect.");
        await drawSection("certificates");
      }
    }, "text danger")));
  return [card(imported), card(rows.length ? rows : row("No imported certificates", `Stored in ${status.database}.`))];
}

// ---------------- Installed apps ----------------

async function apps() {
  const { apps: list } = await api("apps");
  if (!list.length) return card(row("No apps installed", "To install a site, open it and choose “Install as app” in the menu."));
  return card(list.map((a) => h("div", { class: "row" },
    a.icon && h("img", { src: a.icon, alt: "", width: 32, height: 32 }),
    h("div", { class: "grow" }, h("div", { class: "title" }, a.name), h("div", { class: "sub" }, `${a.url} · ${a.profile}`)),
    button("Open", () => api("apps/open", { id: a.id })),
    button("Uninstall", async () => {
      if (await confirm(`Uninstall ${a.name}?`, "Its menu entry and icon are removed. Sign-ins and site data stay.", "Uninstall")) { await api("apps/uninstall", { id: a.id }); await drawSection("apps"); }
    }, "text danger"))));
}

function about() {
  return card(row(`Prism ${data.version}`, `Chromium ${data.chromium}`, button("Check for updates", async () => {
    const { version, page } = await api("settings/check-updates");
    if (version) { toast(`Prism ${version} is available.`); await api("open", { url: page }); } else toast("Prism is up to date.");
  })), row("Data folder", data.data));
}

const SECTIONS = [["general", "General", general], ["appearance", "Appearance", appearance], ["privacy", "Privacy", privacy], ["certificates", "Certificates", certificates], ["passwords", "Passwords", passwords], ["apps", "Apps", apps],
  ["import", "Import", importer], ["profiles", "Profiles", profiles], ["about", "About", about]];

async function drawSection(name) {
  const [, , content] = SECTIONS.find(([id]) => id === name);
  try { sections[name].replaceChildren(...[await content()].flat(Infinity).filter(Boolean)); }
  catch (error) { sections[name].replaceChildren(h("p", { class: "error" }, error.message)); }
}

const links = SECTIONS.map(([id, title]) => h("a", { href: "#" + id, onclick: (e) => {
  if (e.button || e.ctrlKey || e.shiftKey || e.metaKey || e.altKey) return;
  e.preventDefault();
  if (location.hash !== "#" + id) history.pushState(null, "", "#" + id);
  goTo(id);
} }, title));
const pill = h("span", { class: "pill", "aria-hidden": "true" });
const nav = h("nav", { "aria-label": "Sections" }, h("h1", { style: "padding:0 16px 12px" }, "Settings"), pill, links);
const content = h("div", {}, SECTIONS.map(([id, title]) => h("section", {}, h("h2", { id }, title), (sections[id] = h("div")))));
show(h("main", { class: "split" }, nav, content));
await Promise.all(SECTIONS.map(([id]) => drawSection(id)));

// ---------------- Sidebar ----------------

let current;
/** The section chosen in the sidebar. It stays marked until the user scrolls on. */
let pinned = null;

/** Put the pill behind the current link and keep that link visible in the sidebar. */
function placePill() {
  const link = links.find((a) => a.hash === "#" + current);
  if (!link) return;
  Object.assign(pill.style, { width: link.offsetWidth + "px", height: link.offsetHeight + "px", transform: `translate(${link.offsetLeft}px, ${link.offsetTop}px)` });
  // Not scrollIntoView: that would also move the page and cut a smooth scroll short.
  const over = link.offsetTop + link.offsetHeight - nav.scrollTop - nav.clientHeight;
  if (over > 0) nav.scrollTop += over;
  else if (link.offsetTop < nav.scrollTop) nav.scrollTop = link.offsetTop;
}

function mark(id) {
  if (id === current) return;
  current = id;
  links.forEach((a) => a.setAttribute("aria-current", String(a.hash === "#" + id)));
  placePill();
}

const lowest = () => document.documentElement.scrollHeight - innerHeight;

/** The last section whose heading has passed the upper part of the window; at the very bottom, the last one. */
function inView() {
  if (scrollY > 0 && scrollY >= lowest() - 2) return SECTIONS.at(-1)[0];
  const line = Math.min(innerHeight * 0.3, 200);
  const passed = SECTIONS.filter(([id]) => document.getElementById(id).getBoundingClientRect().top <= line);
  return (passed.at(-1) ?? SECTIONS[0])[0];
}

function track() {
  if (pinned) {
    const there = Math.abs(scrollY - pinned.y) <= 2;
    // Still on the way there, or resting there.
    if (there || !pinned.arrived) { pinned.arrived ||= there; return; }
    pinned = null;
  }
  mark(inView());
}

function goTo(id, behavior = matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth") {
  const heading = document.getElementById(id);
  if (!heading || !sections[id]) return;
  const margin = parseFloat(getComputedStyle(heading).scrollMarginTop);
  const y = Math.max(0, Math.min(lowest(), scrollY + heading.getBoundingClientRect().top - margin));
  pinned = { y, arrived: Math.abs(scrollY - y) <= 2 };
  mark(id);
  heading.scrollIntoView({ behavior, block: "start" });
}

addEventListener("scroll", track, { passive: true });
// The user taking over ends a smooth scroll early.
for (const type of ["wheel", "touchstart", "pointerdown", "keydown"]) {
  addEventListener(type, (e) => { if (!nav.contains(e.target)) pinned = null; }, { passive: true });
}
addEventListener("hashchange", () => goTo(location.hash.slice(1) || SECTIONS[0][0]));
addEventListener("resize", track);
// Redrawn sections and opened lists move the headings; a narrow window moves the links.
new ResizeObserver(track).observe(content);
new ResizeObserver(placePill).observe(nav);
// The sections only have their height now.
if (location.hash) goTo(location.hash.slice(1), "auto");
track();
// Only now, so the pill does not slide in from the corner on load.
requestAnimationFrame(() => nav.classList.add("ready"));
