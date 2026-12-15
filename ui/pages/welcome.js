import { api, attempt, button, h, show } from "/common.js";
import { importer } from "/import.js";

const isDefault = h("div");
const data = await attempt(() => api("settings"));
const drawDefault = (yes) => isDefault.replaceChildren(h("div", { class: "row" },
  h("div", { class: "grow" }, h("div", { class: "title" }, "Default browser"),
    h("div", { class: "sub" }, yes ? "Links from other apps open in Prism." : "Open links from other apps in Prism.")),
  yes ? h("span", { class: "ok" }, "Done") : button("Make default", async () => drawDefault((await api("settings/default-browser")).default))));
drawDefault(data?.default);

show(h("main", {},
  h("div", { class: "hero" }, h("img", { src: "/logo.svg", alt: "" }), h("h1", {}, "Welcome to Prism"),
    h("p", {}, "Ads, trackers and cookie banners are already blocked. Bring your things along, or just start browsing.")),
  h("h2", {}, "Import from another browser"),
  (await attempt(importer)) ?? h("p", { class: "muted" }, "The other browsers could not be read."),
  h("h2", {}, "Make it yours"),
  h("div", { class: "card" }, isDefault),
  h("div", { class: "actions", style: "justify-content:center;margin-top:40px" }, h("a", { href: "prism://newtab/", class: "btn primary", style: "text-decoration:none;line-height:36px" }, "Start browsing"))));
