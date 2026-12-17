import { api, attempt, button, confirm, debounce, dialog, field, h, host, icon, latest, show } from "/common.js";

const BAR = "Bookmarks Bar";
let all = [];
const list = h("div");
const search = h("input", { type: "search", placeholder: "Search bookmarks", "aria-label": "Search bookmarks", oninput: debounce(() => draw()) });
const load = latest(() => api("bookmarks", { query: search.value.trim() }));

async function edit(item) {
  const title = h("input", { type: "text", value: item?.title ?? "" });
  const url = h("input", { type: "url", value: item?.url ?? "", required: true, placeholder: "https://" });
  const folder = h("input", { type: "text", value: item?.folder ?? BAR, list: "folders" });
  const folders = h("datalist", { id: "folders" }, [...new Set([BAR, ...all.map((b) => b.folder)])].map((name) => h("option", { value: name })));
  await dialog(item ? "Edit bookmark" : "Add bookmark", [field("Name", title), field("Address", url), field("Folder", folder), folders], "Save",
    () => api("bookmarks/save", { id: item?.id, title: title.value, url: url.value, folder: folder.value }));
  await draw();
}

async function draw() {
  const rows = await load();
  if (!rows) return;
  all = rows;
  const folders = Map.groupBy(rows, (item) => item.folder);
  const names = [...folders.keys()].sort((a, b) => (b === BAR) - (a === BAR) || a.localeCompare(b));
  const nodes = names.flatMap((name) => [h("h2", {}, name), h("div", { class: "card" }, folders.get(name).map((item) => h("div", { class: "row line" },
    icon(item.url),
    h("div", { class: "grow" }, h("div", { class: "title" }, h("a", { href: item.url, title: item.url }, item.title || item.url)), h("div", { class: "sub" }, host(item.url))),
    button("Edit", () => edit(item), "text"),
    button("Remove", async () => {
      if (await confirm("Remove this bookmark?", item.title || item.url, "Remove")) { await api("bookmarks/delete", { id: item.id }); await draw(); }
    }, "text"))))]);
  list.replaceChildren(...(nodes.length ? nodes : [h("p", { class: "empty" }, search.value ? "Nothing matches." : "Press Ctrl+D on a page to keep it here.")]));
}

show(h("main", {}, h("div", { class: "top" }, h("h1", {}, "Bookmarks"), search, button("Add…", () => edit(null)),
  button("Import…", () => { location.href = "prism://settings/#import"; })), list));
// Changed from the bookmarks bar or the star button.
addEventListener("prism-bookmarks", () => attempt(draw));
await attempt(draw);
