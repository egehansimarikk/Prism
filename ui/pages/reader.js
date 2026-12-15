import { api, attempt, h, show } from "/common.js";

const THEMES = [["light", "Light", "#ffffff", "#1b1b1b"], ["sepia", "Sepia", "#f6ecd9", "#4a3a28"], ["dark", "Dark", "#17171a", "#d6d6da"]];
const FORMATS = { b: "strong", i: "em", code: "code" };

const answer = await fetch("/article?id=" + encodeURIComponent(new URLSearchParams(location.search).get("id") ?? ""));
const article = await answer.json();
let look = (await attempt(() => api("reader"))) ?? { font_size: 19, width: 68, theme: "sepia" };

const web = (url) => (/^https?:\/\//.test(url) ? url : null);
const runs = (list) => list.map((run) => {
  if (run.text === "\n") return h("br");
  let node = document.createTextNode(run.text);
  for (const [key, tag] of Object.entries(FORMATS)) if (run[key]) node = h(tag, {}, node);
  return web(run.href) ? h("a", { href: run.href }, node) : node;
});
const block = (b) => {
  switch (b.t) {
    case "h2": case "h3": case "h4": case "h5": case "h6": return h(b.t, {}, runs(b.runs));
    case "pre": return h("pre", {}, runs(b.runs));
    case "ul": case "ol": return h(b.t, {}, b.items.map((item) => h("li", {}, runs(item))));
    case "quote": return h("blockquote", {}, runs(b.runs));
    case "caption": return h("p", { class: "caption" }, runs(b.runs));
    case "img": return web(b.src) && h("img", { src: b.src, alt: b.alt, referrerpolicy: "no-referrer" });
    case "table": return h("div", { class: "scroll" }, h("table", {}, b.rows.map((cells) => h("tr", {}, cells.map((cell) => h("td", {}, runs(cell)))))));
    default: return h("p", {}, runs(b.runs));
  }
};

const css = new CSSStyleSheet();
css.replaceSync(`
  body.reader { background:var(--paper); color:var(--ink); transition:background-color .2s; }
  .bar { position:sticky; top:0; display:flex; gap:8px; justify-content:center; align-items:center; padding:10px; background:var(--paper); z-index:1; border-bottom:1px solid color-mix(in srgb, var(--ink) 15%, transparent); }
  .bar button { height:34px; min-width:34px; border-radius:17px; padding:0 12px; }
  .bar button:hover, .bar button[aria-pressed="true"] { background:color-mix(in srgb, var(--ink) 12%, transparent); }
  article { max-width:calc(var(--width) * 1ch); margin:0 auto; padding:48px 24px 120px; font:var(--size)/1.65 Charter,"Noto Serif",Georgia,serif; overflow-wrap:break-word; }
  article h1 { font-size:1.8em; line-height:1.25; font-weight:700; margin:.2em 0 .4em; }
  article h2, article h3, article h4, article h5, article h6 { font-size:1.25em; font-weight:700; margin:1.6em 0 .5em; line-height:1.3; }
  article h3 { font-size:1.12em; } article h4, article h5, article h6 { font-size:1em; }
  article p, article ul, article ol, article blockquote, article pre, article img, article .scroll { margin:0 0 1.1em; }
  article a { color:inherit; text-decoration-color:color-mix(in srgb, var(--ink) 45%, transparent); text-underline-offset:3px; }
  article .about, article .caption { font:13px/1.5 system-ui,sans-serif; opacity:.75; }
  article .about { margin-bottom:2.4em; }
  article img { max-width:100%; height:auto; border-radius:8px; display:block; }
  article blockquote { border-inline-start:3px solid color-mix(in srgb, var(--ink) 35%, transparent); padding-inline-start:1em; font-style:italic; }
  article pre, article code { font-family:ui-monospace,monospace; font-size:.85em; background:color-mix(in srgb, var(--ink) 8%, transparent); border-radius:6px; }
  article pre { padding:14px; overflow:auto; white-space:pre; } article code { padding:.1em .3em; }
  .scroll { overflow:auto; } td { border:1px solid color-mix(in srgb, var(--ink) 25%, transparent); padding:6px 10px; font-size:.85em; }
  @media print { .bar { display:none; } }`);
document.adoptedStyleSheets = [css];

const bar = h("div", { class: "bar", role: "toolbar", "aria-label": "Reading appearance" });
function draw() {
  const theme = THEMES.find(([id]) => id === look.theme) ?? THEMES[1];
  const style = document.documentElement.style;
  style.setProperty("--paper", theme[2]);
  style.setProperty("--ink", theme[3]);
  style.setProperty("--size", look.font_size + "px");
  style.setProperty("--width", look.width);
  style.colorScheme = theme[0] === "dark" ? "dark" : "light";
  const set = (change) => () => { look = { ...look, ...change }; draw(); attempt(() => api("settings/change", { reader: change })); };
  const step = (label, text, key, by, low, high) => {
    const value = Math.min(high, Math.max(low, look[key] + by));
    return h("button", { type: "button", "aria-label": label, title: label, disabled: value === look[key], onclick: set({ [key]: value }) }, text);
  };
  bar.replaceChildren(
    step("Smaller text", "A−", "font_size", -1, 12, 36), step("Larger text", "A+", "font_size", 1, 12, 36),
    step("Narrower column", "→←", "width", -6, 40, 120), step("Wider column", "←→", "width", 6, 40, 120),
    ...THEMES.map(([id, label]) => h("button", { type: "button", "aria-pressed": String(id === theme[0]), onclick: set({ theme: id }) }, label)));
}
draw();

if (article.gone) {
  show(h("main", {}, h("p", { class: "empty" }, "This article is no longer in memory. Open the page again and choose Reader mode.")));
} else {
  document.title = article.title;
  if (article.language) document.documentElement.lang = article.language;
  const about = [article.author, article.published && !isNaN(Date.parse(article.published)) && new Date(article.published).toLocaleDateString(undefined, { dateStyle: "long" }), `${article.minutes} min`].filter(Boolean).join(" · ");
  show(bar, h("article", { dir: article.direction === "rtl" ? "rtl" : "ltr" },
    h("p", { class: "about", style: "margin:0" }, web(article.url) ? h("a", { href: article.url }, article.site) : article.site),
    h("h1", {}, article.title), h("p", { class: "about" }, about), article.content.map(block)));
}
