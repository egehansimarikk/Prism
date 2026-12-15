import { api, attempt, button, h, show } from "/common.js";

const list = h("div");
let drawn = "";

function controls(item) {
  const act = (label, what, kind = "text") => button(label, async () => { await api("downloads/act", { id: item.id, what }); await draw(); }, kind);
  switch (item.state) {
    case "active": return [act("Pause", "pause"), act("Cancel", "cancel")];
    case "paused": return [act("Resume", "resume"), act("Cancel", "cancel")];
    case "completed": return [item.exists && act("Open", "open"), item.exists && act("Show in folder", "folder"), act("Remove from list", "remove")];
    default: return [item.url && act("Try again", "retry"), act("Remove from list", "remove")];
  }
}

async function draw() {
  const rows = await api("downloads");
  // Unchanged rows stay in place, so that a button does not move under the pointer.
  const state = JSON.stringify(rows);
  if (state === drawn) return rows;
  drawn = state;
  list.replaceChildren(rows.length ? h("div", { class: "card" }, rows.map((item) => {
    const running = item.state === "active" || item.state === "paused";
    return h("div", { class: "row stack" },
      h("div", { class: "grow" }, h("div", { class: "title" }, item.name),
        h("div", { class: "sub" + (item.state === "failed" ? " error" : "") }, [item.detail, !running && item.when, item.state === "completed" && !item.exists && "File moved or deleted"].filter(Boolean).join(" · ")),
        running && h("progress", { max: 1, value: item.progress > 0 ? item.progress : undefined, "aria-label": "Progress" })),
      h("div", { class: "actions" }, controls(item)));
  })) : h("p", { class: "empty" }, "Files you download appear here."));
  return rows;
}

show(h("main", {}, h("div", { class: "top" }, h("h1", {}, "Downloads"),
  button("Clear finished", async () => { await api("downloads/clear"); await draw(); })), list));

const tick = async () => {
  const rows = document.hidden ? [] : await attempt(draw);
  setTimeout(tick, rows?.some((r) => r.state === "active") ? 500 : 2000);
};
tick();
