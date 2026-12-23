import { api, attempt, button, clock, confirm, field, guarded, h, host, icon, show, toast } from "/common.js";

const MASK = "••••••••••••";
/** With "every time" there is no lock that would hide a shown password again. */
const SHOWN_FOR = 30_000;
const ICONS = {
  add: "M19 13h-6v6h-2v-6H5v-2h6V5h2v6h6z",
  back: "M20 11H7.83l5.59-5.59L12 4l-8 8 8 8 1.41-1.41L7.83 13H20z",
  show: "M12 4.5C7 4.5 2.73 7.61 1 12c1.73 4.39 6 7.5 11 7.5s9.27-3.11 11-7.5c-1.73-4.39-6-7.5-11-7.5zM12 17a5 5 0 1 1 0-10 5 5 0 0 1 0 10zm0-8a3 3 0 1 0 0 6 3 3 0 0 0 0-6z",
  hide: "M12 7a5 5 0 0 1 5 5c0 .65-.13 1.26-.36 1.83l2.92 2.92A11.8 11.8 0 0 0 23 12c-1.73-4.39-6-7.5-11-7.5-1.4 0-2.74.25-3.98.7l2.16 2.16C10.74 7.13 11.35 7 12 7zM2 4.27l2.28 2.28.46.46A11.8 11.8 0 0 0 1 12c1.73 4.39 6 7.5 11 7.5 1.55 0 3.03-.3 4.38-.84l.42.42L19.73 22 21 20.73 3.27 3zm5.53 5.53 1.55 1.55A3 3 0 0 0 12.65 14.9l1.55 1.55A5 5 0 0 1 7.53 9.8zm4.31-.78 3.15 3.15.02-.16a3 3 0 0 0-3-3z",
};
const COLLATOR = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
const name = (a) => host(a.origin).replace(/^www\./, "");
const byName = (a, b) => COLLATOR.compare(name(a), name(b)) || COLLATOR.compare(a.username, b.username);
const ORDERS = {
  name: ["Name A–Z", byName],
  used: ["Recently used", (a, b) => b.used_at - a.used_at || byName(a, b)],
  added: ["Date added", (a, b) => b.created_at - a.created_at || byName(a, b)],
};

let accounts = [];
let gate = {};
let selected = null;
/** Hides what the right side shows of a password; replaced whenever that is drawn. */
let conceal = () => {};

function round(label, shape, onclick) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  svg.append(path);
  const own = button(svg, onclick);
  own.className = "round";
  own.draw = (text, which) => { path.setAttribute("d", ICONS[which]); own.title = text; own.setAttribute("aria-label", text); };
  own.draw(label, shape);
  return own;
}

// ---------------- The lock ----------------

const left = h("span");
const lockButton = button("Lock", async () => { stand(await api("passwords/lock")); toast("Your passwords are locked."); });
let ticking;

/** Take over how the lock stands from any answer that says it. */
function stand(answer) {
  const was = gate.unlocked;
  gate = { ...answer.gate, end: answer.gate.left == null ? null : performance.now() + answer.gate.left };
  if (was && !gate.unlocked) conceal();
  tick();
  return answer;
}

function tick() {
  clearTimeout(ticking);
  const ms = gate.end == null ? null : gate.end - performance.now();
  if (gate.unlocked && ms != null && ms <= 0) { gate.unlocked = false; conceal(); }
  lockButton.hidden = !gate.unlocked;
  left.textContent = !gate.unlocked ? "" : ms == null ? "Unlocked until this tab closes" : `Unlocked for ${clock(ms)}`;
  if (gate.unlocked && ms != null) ticking = setTimeout(tick, Math.max(50, ms % 1000 || 1000));
}

const ask = async (call, body) => stand(await guarded("passwords/" + call, body));

// ---------------- The list ----------------

const search = h("input", { type: "search", placeholder: "Search passwords", "aria-label": "Search passwords", oninput: () => drawList() });
const order = h("select", { "aria-label": "Sort by", onchange: () => drawList() }, Object.entries(ORDERS).map(([id, [text]]) => h("option", { value: id }, text)));
const count = h("span", { class: "badge", role: "status" });
const list = h("div", { class: "list", role: "group", "aria-label": "Saved logins", onkeydown: (e) => {
  const step = { ArrowDown: "nextElementSibling", ArrowUp: "previousElementSibling" }[e.key];
  if (!step) return;
  e.preventDefault();
  document.activeElement[step]?.focus();
} });
const detail = h("section", { class: "card detail", "aria-label": "Login" });

function drawList() {
  const wanted = search.value.trim().toLowerCase();
  const found = accounts.filter((a) => (a.origin + " " + a.username).toLowerCase().includes(wanted)).sort(ORDERS[order.value][1]);
  count.textContent = wanted ? `${found.length} of ${accounts.length}` : accounts.length.toLocaleString();
  count.setAttribute("aria-label", `${count.textContent} logins`);
  list.replaceChildren(...(found.length ? found.map((a) => h("button", { type: "button", class: "login", "data-id": a.id, "aria-current": String(a.id === selected), onclick: () => open(a.id) },
    icon(a.origin), h("span", {}, h("span", { class: "title" }, name(a)), h("span", { class: "sub" }, a.username || "no user name"))))
    : [h("p", { class: "empty" }, accounts.length ? "Nothing matches." : "No saved passwords.")]));
}

async function load() {
  const answer = stand(await api("passwords"));
  accounts = answer.accounts;
  drawList();
}

function mark(id) {
  selected = id;
  for (const row of list.querySelectorAll(".login")) row.setAttribute("aria-current", String(Number(row.dataset.id) === id));
}

// ---------------- One login ----------------

const day = (seconds) => new Date(seconds * 1000).toLocaleDateString(undefined, { day: "numeric", month: "long", year: "numeric" });

/** Put something on the right side; `hide` conceals the password in it. */
function place(hide, ...nodes) {
  conceal();
  conceal = hide;
  detail.replaceChildren(...nodes);
  detail.scrollTop = 0;
}

function open(id) {
  mark(id);
  const account = accounts.find((a) => a.id === id);
  main.classList.toggle("open", Boolean(account));
  if (!account) {
    return place(() => {}, h("p", { class: "empty" }, accounts.length ? "Choose a login to see it." : "Logins you save on websites appear here. You can also add one yourself."));
  }
  const site = h("a", { href: account.origin, onclick: (e) => { e.preventDefault(); attempt(() => api("open", { url: account.origin })); } }, account.origin);
  const secret = h("span", { class: "secret" }, MASK);
  let shown = false, timer;
  const hide = () => {
    clearTimeout(timer);
    shown = false;
    secret.textContent = MASK;
    eye.draw("Show password", "show");
  };
  const eye = round("Show password", "show", async () => {
    if (shown) return hide();
    const { password } = await ask("reveal", { id });
    // Another login was chosen while the question was open.
    if (!eye.isConnected) return;
    shown = true;
    secret.textContent = password;
    eye.draw("Hide password", "hide");
    if (gate.every_time) timer = setTimeout(hide, SHOWN_FOR);
  });
  place(hide,
    h("div", { class: "head" }, round("Back to the list", "back", () => open(null)), icon(account.origin), h("div", {}, h("h2", {}, name(account)), site)),
    h("div", { class: "item" }, h("div", { class: "label" }, "User name"), h("div", { class: "value" }, h("span", {}, account.username || "no user name"),
      account.username && button("Copy", async () => { await api("passwords/copy-username", { id }); toast("User name copied."); }))),
    h("div", { class: "item" }, h("div", { class: "label" }, "Password"), h("div", { class: "value" }, secret, eye,
      button("Copy", async () => { const { seconds } = await ask("copy", { id }); toast(`Password copied. It is taken off the clipboard in ${seconds} seconds.`); }))),
    h("div", { class: "dates" }, h("span", {}, "Added ", day(account.created_at)), h("span", {}, account.used_at ? "Last used " + day(account.used_at) : "Not used yet")),
    h("div", { class: "actions" }, button("Edit", async () => { const { password } = await ask("edit", { id }); if (selected === id) edit(account, password); }),
      button("Delete", async () => {
        if (!await confirm("Delete this password?", `${name(account)}, ${account.username || "no user name"}`, "Delete")) return;
        await ask("delete", { id });
        await load();
        open(null);
        toast("The login was deleted.");
      }, "text danger")));
  detail.querySelector(".round").classList.add("back");
}

/** The form for a new login, or for `account` with its `password`. */
function edit(account, password = "") {
  const site = h("input", { type: "url", value: account?.origin ?? "", placeholder: "https://example.com", required: true });
  const user = h("input", { type: "text", value: account?.username ?? "", autocomplete: "off", spellcheck: "false" });
  const secret = h("input", { type: "password", value: password, autocomplete: "new-password", required: true });
  const problem = h("p", { class: "error", role: "alert" });
  const submit = h("button", { class: "btn primary" }, "Save");
  /** Locked while editing: what the user did not type themselves is gone from the page. */
  let locked = false;
  const draw = (visible) => { secret.type = visible ? "text" : "password"; eye.draw(visible ? "Hide password" : "Show password", visible ? "hide" : "show"); };
  const eye = round("Show password", "show", async () => {
    if (secret.type === "text") return draw(false);
    if (locked) {
      const answer = await ask("edit", { id: account.id });
      if (!secret.value) secret.value = password = answer.password;
      secret.required = true;
      secret.placeholder = "";
      locked = false;
    }
    draw(true);
  });
  const hide = () => {
    draw(false);
    if (!account) return;
    locked = true;
    if (secret.value === password) secret.value = "";
    password = "";
    secret.required = false;
    secret.placeholder = secret.value ? "" : "Unchanged";
  };
  const save = async (event) => {
    event.preventDefault();
    problem.textContent = "";
    submit.disabled = true;
    try {
      const values = { site: site.value, username: user.value };
      let id = account?.id;
      if (account) await ask("save", { ...values, id, ...(secret.value && { password: secret.value }) });
      else ({ id } = await ask("add", { ...values, password: secret.value }));
      await load();
      open(id);
      toast(account ? "The changes were saved." : "The login was saved.");
    } catch (error) { problem.textContent = error.message; }
    submit.disabled = false;
  };
  main.classList.add("open");
  place(hide, h("div", { class: "head" }, account && icon(account.origin), h("h2", {}, account ? "Edit " + name(account) : "Add a login")),
    h("form", { class: "form", onsubmit: save }, field("Site", site), field("User name", user),
      h("div", { class: "field" }, field("Password", h("span", { class: "value" }, secret, eye))), problem,
      h("div", { class: "actions" }, submit, button("Cancel", () => open(account?.id ?? null), "text"))));
  (account ? user : site).focus();
}

const main = h("main", {},
  h("div", { class: "top" }, h("h1", {}, "Passwords"), h("div", { class: "state" }, left, lockButton),
    button("Settings", () => api("passwords/settings"), "text")),
  h("section", { class: "card side", "aria-label": "Logins" },
    h("div", { class: "tools" }, search, round("Add a login", "add", () => { mark(null); edit(null); })),
    h("div", { class: "order" }, order, count), list),
  detail);
show(main);
// Locked by Prism (sleep, another tab), or a login was saved on a website.
addEventListener("prism-passwords", () => attempt(async () => { await load(); if (!gate.unlocked) conceal(); }));
await attempt(load);
open(null);
search.focus();
