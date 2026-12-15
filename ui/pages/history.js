import { api, attempt, button, confirm, h, host, icon, latest, debounce, show, toast } from "/common.js";

const STEP = 200;
let limit = STEP;
const list = h("div");
const more = button("Show more", () => { limit += STEP; return draw(); }, "text");
const search = h("input", { type: "search", placeholder: "Search history", "aria-label": "Search history", oninput: debounce(() => { limit = STEP; draw(); }) });

const day = (seconds) => new Date(seconds * 1000).toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long", year: "numeric" });
const time = (seconds) => new Date(seconds * 1000).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
const load = latest(() => api("history", { query: search.value.trim(), limit }));

async function draw() {
  const rows = await load();
  if (!rows) return;
  const nodes = [];
  let current, card;
  for (const item of rows) {
    if (day(item.at) !== current) {
      current = day(item.at);
      card = h("div", { class: "card" });
      nodes.push(h("h2", {}, current), card);
    }
    const line = h("div", { class: "row line" },
      h("span", { class: "muted" }, time(item.at)), icon(item.url),
      h("div", { class: "grow" }, h("div", { class: "title" }, h("a", { href: item.url, title: item.url }, item.title || item.url)), h("div", { class: "sub" }, host(item.url))),
      button("Remove", async () => { await api("history/delete", { id: item.id }); line.remove(); }, "text"));
    card.append(line);
  }
  list.replaceChildren(...(nodes.length ? nodes : [h("p", { class: "empty" }, search.value ? "Nothing matches." : "Pages you visit appear here.")]));
  more.hidden = rows.length < limit;
}

show(h("main", {},
  h("div", { class: "top" }, h("h1", {}, "History"), search,
    button("Clear history…", async () => {
      if (await confirm("Clear all history?", "Every visited page is removed from this profile. This cannot be undone.", "Clear history")) {
        await api("settings/clear", { history: true });
        toast("History cleared.");
        await draw();
      }
    })),
  list, h("div", { class: "actions", style: "justify-content:center;margin-top:16px" }, more)));
await attempt(draw);
search.focus();
