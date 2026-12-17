import { api, attempt, button, h, show } from "/common.js";

const list = h("div");
const speed = h("span", { class: "muted", role: "status" });
/** What is on screen, by download: the row's element and the data it was made from. */
const shown = new Map();
/** Open SHA-256 panels and what was typed into them. */
const expected = new Map();

const running = (item) => ["active", "queued", "paused"].includes(item.state);

function megabytes(bytes) {
  return `${(bytes / 1e6).toFixed(1)} MB/s`;
}

function controls(item) {
  const act = (label, what, kind = "text") => button(label, async () => { await api("downloads/act", { id: item.id, what }); await draw(); }, kind);
  switch (item.state) {
    case "active":
    case "queued": return [act("Pause", "pause"), act("Cancel", "cancel")];
    case "paused": return [act("Resume", "resume"), act("Cancel", "cancel")];
    case "completed": return [
      item.exists && act("Open", "open"), item.exists && act("Show in folder", "folder"),
      item.exists && button("SHA-256", () => toggleCheck(item), "text"), act("Remove from list", "remove"),
    ];
    default: return [item.url && act("Try again", "retry"), act("Remove from list", "remove")];
  }
}

const verify = (id) => api("downloads/act", { id, what: "verify", expected: expected.get(id) ?? "" });

async function toggleCheck(item) {
  if (expected.delete(item.id)) return draw();
  expected.set(item.id, "");
  await verify(item.id);
  await draw();
}

const RESULTS = { hashing: "Computing…", match: "The file matches.", mismatch: "The file does not match.", error: "The file cannot be read." };

function checkPanel(item) {
  if (!expected.has(item.id) || item.state !== "completed") return null;
  const input = h("input", {
    type: "text", class: "hash", value: expected.get(item.id), placeholder: "Paste the expected SHA-256", "aria-label": "Expected SHA-256", spellcheck: "false",
    oninput: (event) => { expected.set(item.id, event.target.value); attempt(async () => { await verify(item.id); await draw(); }); },
  });
  return h("div", { class: "check" },
    h("code", {}, item.sha256),
    input,
    h("div", { class: "sub verdict" + (item.check === "mismatch" || item.check === "error" ? " error" : "") }, RESULTS[item.check] ?? ""));
}

function element(item) {
  return h("div", { class: "row stack", "data-id": item.id },
    h("div", { class: "grow" },
      h("div", { class: "title" }, item.name, item.threads > 0 && h("span", { class: "badge" }, item.threads === 1 ? "1 thread" : `${item.threads} threads`)),
      h("div", { class: "sub" + (item.state === "failed" ? " error" : "") },
        [item.detail, !running(item) && item.when, item.state === "completed" && !item.exists && "File moved or deleted"].filter(Boolean).join(" · ")),
      running(item) && h("progress", { max: 1, value: item.progress > 0 ? item.progress : undefined, "aria-label": "Progress" }),
      checkPanel(item)),
    h("div", { class: "actions" }, controls(item)));
}

/** Replace only what changed, so that buttons do not move under the pointer and typing is not lost. */
function update(card, rows) {
  const ids = new Set(rows.map((item) => item.id));
  for (const [id, old] of shown) if (!ids.has(id)) { old.element.remove(); shown.delete(id); }
  rows.forEach((item, at) => {
    const state = JSON.stringify([item, expected.has(item.id)]);
    let old = shown.get(item.id);
    if (old?.state !== state) {
      const typing = old?.element.querySelector("input.hash:focus");
      if (typing) {
        // Keep the field itself; only the verdict and the hash change under it.
        const next = element(item);
        for (const part of [".check code", ".check .verdict"]) old.element.querySelector(part)?.replaceWith(next.querySelector(part) ?? "");
        old.state = state;
      } else {
        const next = element(item);
        old?.element.replaceWith(next);
        old = { element: next, state };
        shown.set(item.id, old);
      }
    }
    if (card.children[at] !== old.element) card.insertBefore(old.element, card.children[at] ?? null);
  });
}

async function draw() {
  const rows = await api("downloads");
  const total = rows.reduce((sum, item) => sum + (item.state === "active" ? item.speed : 0), 0);
  speed.textContent = total > 0 ? megabytes(total) : "";
  if (!rows.length) {
    shown.clear();
    list.replaceChildren(h("p", { class: "empty" }, "Files you download appear here."));
    return rows;
  }
  let card = list.querySelector(".card");
  if (!card) {
    card = h("div", { class: "card" });
    list.replaceChildren(card);
  }
  update(card, rows);
  return rows;
}

show(h("main", {}, h("div", { class: "top" }, h("h1", {}, "Downloads"), speed,
  button("Clear finished", async () => { await api("downloads/clear"); await draw(); })), list));

const tick = async () => {
  const rows = document.hidden ? [] : await attempt(draw);
  setTimeout(tick, rows?.some((r) => r.state === "active" || r.state === "queued" || r.check === "hashing") ? 500 : 2000);
};
tick();
