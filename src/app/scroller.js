// Evaluated in the page by `capture.rs` as `(<this function>)(op, top)`; the
// scrolling container is picked once ("begin"), moved ("scroll"), and put back
// ("end"). Answers where it stands and which part of the window it covers.
async (op, top) => {
  const key = Symbol.for("prism.shot");
  const doc = document;
  const root = doc.scrollingElement || doc.documentElement;
  const style = (el) => getComputedStyle(el).overflowY;
  const clipped = (o) => o === "hidden" || o === "clip";
  const scrolls = (el) => el.scrollHeight - el.clientHeight > 1;
  if (op === "begin") {
    let el = null;
    const html = doc.documentElement;
    // `overflow` on <html> (or on <body> when <html> leaves it alone) is what the window itself obeys.
    const locked = clipped(style(html)) || (style(html) === "visible" && doc.body && clipped(style(doc.body)));
    if (scrolls(root) && !locked) {
      el = root;
    } else {
      // An inner container that takes up most of the window.
      let best = 0;
      for (const e of doc.querySelectorAll("*")) {
        if (!scrolls(e)) continue;
        const o = style(e);
        if (o !== "auto" && o !== "scroll" && o !== "overlay") continue;
        const r = e.getBoundingClientRect();
        const w = Math.min(r.right, innerWidth) - Math.max(r.left, 0);
        const h = Math.min(r.bottom, innerHeight) - Math.max(r.top, 0);
        if (w > 0 && h > 0 && w * h > best) {
          best = w * h;
          el = e;
        }
      }
      if (best < 0.4 * innerWidth * innerHeight) el = null;
    }
    el = el || root;
    // Sticky bars would repeat in every picture: laid out where they belong in the page they stay
    // in place once. Fixed ones are hidden after the first picture (see "scroll").
    const touched = [];
    const fixed = [];
    for (const e of doc.querySelectorAll("*")) {
      const position = getComputedStyle(e).position;
      if (position === "sticky") {
        touched.push([e, e.style.getPropertyValue("position"), e.style.getPropertyPriority("position")]);
        e.style.setProperty("position", "static", "important");
      } else if (position === "fixed") {
        fixed.push(e);
      }
    }
    Object.defineProperty(doc, key, { value: { el, start: el.scrollTop, touched, fixed, hidden: false }, configurable: true });
  }
  const state = doc[key];
  if (!state) return null;
  const el = state.el;
  const put = (e, value, priority) => (value ? e.style.setProperty("position", value, priority) : e.style.removeProperty("position"));
  if (op === "end") {
    for (const [e, value, priority] of state.touched) put(e, value, priority);
    for (const [e, value, priority] of state.hiding || []) value ? e.style.setProperty("visibility", value, priority) : e.style.removeProperty("visibility");
    el.scrollTo({ top: state.start, behavior: "instant" });
    delete doc[key];
    return null;
  }
  if (op === "scroll") {
    if (top > 0 && !state.hidden) {
      state.hidden = true;
      state.hiding = state.fixed.map((e) => [e, e.style.getPropertyValue("visibility"), e.style.getPropertyPriority("visibility")]);
      for (const e of state.fixed) e.style.setProperty("visibility", "hidden", "important");
    }
    el.scrollTo({ top, behavior: "instant" });
    // Two frames: the first applies the scroll, the second has painted it. A page that
    // is not drawing (no frames) must not hang the capture.
    await new Promise((done) => {
      const giveUp = setTimeout(done, 300);
      requestAnimationFrame(() => requestAnimationFrame(() => (clearTimeout(giveUp), done())));
    });
  }
  const isRoot = el === root;
  const r = el.getBoundingClientRect();
  return {
    y: el.scrollTop,
    max: el.scrollHeight - el.clientHeight,
    x: isRoot ? 0 : r.left + el.clientLeft,
    top: isRoot ? 0 : r.top + el.clientTop,
    w: el.clientWidth,
    h: el.clientHeight,
    vw: innerWidth,
  };
}
