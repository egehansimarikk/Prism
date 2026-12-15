import { api, attempt, button, confirm, dialog, field, h, show, toast, toggle } from "/common.js";

const root = h("main");
let data;

const reload = async (work) => { data = await work; draw(); };
const act = (id, what, more) => reload(api("extensions/act", { id, what, ...more }));
const script = (id, what, more) => reload(api("scripts/act", { id, what, ...more }));

function installed(item) {
  return h("div", { class: "row stack" },
    item.icon ? h("img", { class: "icon", alt: "", src: item.icon }) : h("span", { class: "icon letter" }, item.name.charAt(0)),
    h("div", { class: "grow" }, h("div", { class: "title" }, item.name, " ", h("span", { class: "sub" }, item.version, item.unpacked && " · unpacked")),
      h("div", { class: "sub" }, item.description),
      item.permissions.length > 0 && h("div", { class: "sub" }, "Can: " + item.permissions.join(", ")),
      item.error && h("div", { class: "sub error" }, item.error)),
    h("div", { class: "actions" },
      item.options && button("Options", () => api("extensions/act", { id: item.id, what: "options" }), "text"),
      button(item.pinned ? "Unpin" : "Pin", () => act(item.id, "pin", { on: !item.pinned }), "text"),
      button("Remove", async () => {
        if (await confirm(`Remove ${item.name}?`, "The extension and its data are deleted from this profile.", "Remove")) await act(item.id, "remove");
      }, "text danger"),
      toggle(`${item.name} on`, item.enabled, (on) => act(item.id, "enable", { on }))));
}

function store() {
  const have = new Set(data.installed.map((e) => e.id));
  const groups = Map.groupBy(data.catalog, (item) => item.category);
  return [...groups].flatMap(([name, items]) => [h("h2", {}, name), h("div", { class: "grid" }, items.map((item) => h("div", { class: "card" },
    h("h3", {}, item.name), h("p", { class: "sub" }, item.what),
    h("div", { class: "actions" },
      have.has(item.id) ? h("span", { class: "ok" }, "Installed") : button("Add to Prism", async () => {
        await act(item.id, "install");
      }, "primary"),
      h("a", { href: "https://chromewebstore.google.com/detail/" + item.id }, "Details")))))]);
}

async function editor(id, kind) {
  const loaded = await api("scripts/source", { id, kind });
  const source = h("textarea", { style: "height:55vh", spellcheck: "false", "aria-label": "Source code", value: loaded.source });
  const saved = await dialog(id ? "Edit source" : kind === "style" ? "New style" : "New script", source, "Save", () => api("scripts/save", { id, source: source.value }), { wide: true });
  if (saved) await reload(api("extensions"));
}

const lines = (text) => text.split("\n").map((l) => l.trim()).filter(Boolean);

async function scriptSettings(item) {
  const { settings, vars, values } = await api("scripts/source", { id: item.id });
  const matches = h("textarea", { style: "height:80px", value: settings.user_matches.join("\n"), placeholder: "https://example.com/*" });
  const excludes = h("textarea", { style: "height:80px", value: settings.user_excludes.join("\n") });
  const inputs = vars.map((v) => {
    const now = settings.vars[v.name] ?? v.default;
    let input;
    if (v.kind === "checkbox") input = h("input", { type: "checkbox", checked: now === "1" || now === "true" });
    else if (v.options.length) input = h("select", {}, v.options.map(([value, label]) => h("option", { value, selected: value === now }, label)));
    else input = h("input", { type: v.kind === "number" || v.kind === "range" ? "number" : "text", step: "any", value: now });
    return [v, input];
  });
  const saved = await dialog(item.name, [
    inputs.map(([v, input]) => field(v.label || v.name, input)),
    field("Also run on these addresses, one per line", matches), field("Never run on these addresses", excludes),
    values > 0 && h("div", {}, button(`Delete its ${values} stored values`, async () => { await api("scripts/act", { id: item.id, what: "clear-values" }); toast("Stored values deleted."); }, "text danger")),
  ], "Save", () => {
    const chosen = { ...settings.vars };
    for (const [v, input] of inputs) chosen[v.name] = v.kind === "checkbox" ? (input.checked ? "1" : "0") : input.value;
    return script(item.id, "settings", { settings: { ...settings, user_matches: lines(matches.value), user_excludes: lines(excludes.value), vars: chosen } });
  });
  return saved;
}

function scripts() {
  const url = h("input", { type: "url", placeholder: "Address of a .user.js or .user.css file", "aria-label": "Address of a script or style", style: "flex:1" });
  const rows = data.scripts.map((item) => h("div", { class: "row stack" },
    h("div", { class: "grow" }, h("div", { class: "title" }, item.name, " ", h("span", { class: "sub" }, item.version, item.kind === "style" ? " · style" : " · script")),
      h("div", { class: "sub" }, item.description), h("div", { class: "sub" }, item.sites), item.error && h("div", { class: "sub error" }, item.error)),
    h("div", { class: "actions" },
      item.updates && button("Update", () => script(item.id, "update"), "text"),
      button("Settings", () => scriptSettings(item), "text"), button("Edit", () => editor(item.id), "text"),
      button("Remove", async () => { if (await confirm(`Remove ${item.name}?`, "The code and its stored values are deleted.", "Remove")) await script(item.id, "remove"); }, "text danger"),
      toggle(`${item.name} on`, item.enabled, (on) => script(item.id, "enable", { on })))));
  return [h("h2", {}, "Userscripts and styles"), h("div", { class: "card" }, rows,
    h("form", { class: "row stack", onsubmit: (e) => { e.preventDefault(); attempt(() => script(null, "install", { url: url.value })); } }, url,
      h("button", { class: "btn" }, "Install"), button("New script", () => editor(null, "script"), "text"), button("New style", () => editor(null, "style"), "text")))];
}

let developerOpen = false;
function draw() {
  const developer = h("details", { open: developerOpen, ontoggle: (e) => { developerOpen = e.target.open; } }, h("summary", {}, "Developer mode"),
    h("div", { class: "card" },
      h("div", { class: "row" }, h("div", { class: "grow" }, h("div", { class: "title" }, "Load unpacked extensions"), h("div", { class: "sub" }, "For people who write extensions.")),
        toggle("Developer mode", data.config.developer_mode, async (on) => { await api("settings/change", { extensions: { developer_mode: on } }); await reload(api("extensions")); })),
      data.config.developer_mode && h("div", { class: "row" }, button("Choose a folder…", () => act("", "load-unpacked")))));
  root.replaceChildren(
    h("div", { class: "top" }, h("h1", {}, "Extensions"), button("Update all", async () => { await act("", "update"); toast("Extensions are up to date. New versions start with the next launch."); }),
      h("a", { href: "https://chromewebstore.google.com/" }, "Chrome Web Store")),
    h("div", { class: "card" }, data.installed.length ? data.installed.map(installed) : h("p", { class: "empty" }, "No extensions yet. Add one below, or from the Chrome Web Store.")),
    ...store(), ...scripts(), developer);
}

show(root);
await attempt(() => reload(api("extensions")));
// Something may have been installed from the store in another tab.
addEventListener("visibilitychange", () => { if (!document.hidden && !document.querySelector("dialog")) attempt(() => reload(api("extensions"))); });
