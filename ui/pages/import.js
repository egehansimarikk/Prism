// Bringing data over from another browser; used by Settings and Welcome.
import { api, button, h, plural, toast } from "/common.js";

const KINDS = [["bookmarks", "Bookmarks"], ["history", "History"], ["passwords", "Passwords"], ["tabs", "Open tabs"]];

export async function importer() {
  const sources = await api("import/sources");
  if (!sources.length) return h("div", { class: "card" }, h("p", { class: "empty" }, "No other browser was found on this computer."));
  const wanted = Object.fromEntries(KINDS.map(([id]) => [id, true]));
  const kinds = h("div", { class: "row stack" }, KINDS.map(([id, label]) =>
    h("label", { class: "check" }, h("input", { type: "checkbox", checked: true, onchange: (e) => { wanted[id] = e.target.checked; } }), label)));
  const rows = sources.map((source) => {
    const result = h("div", { class: "sub" }, source.profile);
    return h("div", { class: "row" },
      h("div", { class: "grow" }, h("div", { class: "title" }, source.browser), result),
      button("Import", async () => {
        if (!Object.values(wanted).some(Boolean)) { toast("Choose what to import."); return; }
        result.textContent = "Importing…";
        try {
          const report = await api("import/run", { id: source.id, wanted });
          const parts = [plural(report.bookmarks, "bookmark"), plural(report.history, "visited page"), plural(report.passwords, "password"), plural(report.tabs, "tab")];
          result.replaceChildren(h("span", { class: "ok" }, "Imported " + parts.join(", ") + "."), report.notes.map((note) => h("div", {}, note)));
        } catch (error) {
          result.replaceChildren(h("span", { class: "error" }, error.message));
        }
      }, "primary"));
  });
  return h("div", { class: "card" }, kinds, rows);
}
