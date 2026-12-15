// Shared by Prism's own pages.

const token = document.querySelector('meta[name="prism-token"]').content;

export async function api(call, body) {
  const answer = await fetch("/api/" + call, { method: "POST", headers: { "X-Prism-Token": token }, body: JSON.stringify(body ?? {}) });
  const value = await answer.json().catch(() => ({}));
  if (!answer.ok) throw Object.assign(new Error(value.error || "Prism did not answer."), { status: answer.status });
  return value;
}

/** h("div", {class: "x", onclick: f}, child, …); strings become text, never HTML. */
export function h(tag, props, ...children) {
  const el = document.createElement(tag);
  for (const [name, value] of Object.entries(props ?? {})) {
    if (value == null || value === false) continue;
    if (name.startsWith("on")) el.addEventListener(name.slice(2), value);
    else if (["value", "checked", "disabled", "hidden", "selected"].includes(name)) el[name] = value;
    else el.setAttribute(name, value === true ? "" : value);
  }
  el.append(...children.flat(Infinity).filter((c) => c != null && c !== false));
  return el;
}

export const show = (...nodes) => document.getElementById("app").replaceChildren(...nodes);

let toastTimer;
export function toast(text) {
  let bar = document.getElementById("toast");
  if (!bar) {
    bar = h("div", { id: "toast", role: "status", popover: "manual" });
    document.body.append(bar);
  }
  bar.textContent = text;
  // In the top layer, so it is also visible above a dialog.
  if (bar.matches(":popover-open")) bar.hidePopover();
  bar.showPopover();
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => bar.hidePopover(), 5000);
}

/** Run an action; a failure is shown, not thrown. */
export async function attempt(work) {
  try { return await work(); } catch (error) { toast(error.message); return undefined; }
}

export function button(label, onclick, kind = "") {
  return h("button", {
    type: "button", class: "btn " + kind,
    onclick: async (event) => {
      const own = event.currentTarget;
      own.disabled = true;
      await attempt(() => onclick(event));
      own.disabled = false;
    },
  }, label);
}

export function toggle(label, checked, onchange) {
  return h("input", {
    type: "checkbox", role: "switch", class: "switch", "aria-label": label, checked,
    onchange: async (event) => {
      const own = event.currentTarget;
      try { await onchange(own.checked); } catch (error) { own.checked = !own.checked; toast(error.message); }
    },
  });
}

export function row(title, sub, ...controls) {
  return h("div", { class: "row" }, h("div", { class: "grow" }, h("div", { class: "title" }, title), sub && h("div", { class: "sub" }, sub)), controls);
}

export const field = (label, input) => h("label", { class: "field" }, label, input);

/** A dialog; `save` returns false to keep it open. Resolves to whether it was accepted. */
export function dialog(title, body, accept, save, { wide, danger } = {}) {
  return new Promise((resolve) => {
    let accepted = false;
    const problem = h("p", { class: "error", role: "alert" });
    const submit = h("button", { class: "btn " + (danger ? "danger" : "primary") }, accept);
    const form = h("form", {
      class: "form",
      onsubmit: async (event) => {
        event.preventDefault();
        problem.textContent = "";
        submit.disabled = true;
        try {
          if ((await save?.()) !== false) { accepted = true; box.close(); }
        } catch (error) { problem.textContent = error.message; }
        submit.disabled = false;
      },
    }, body, problem, h("div", { class: "actions" }, h("button", { type: "button", class: "btn text", onclick: () => box.close() }, "Cancel"), submit));
    const box = h("dialog", { class: wide ? "wide" : "", onclose: () => { box.remove(); resolve(accepted); } }, h("h2", {}, title), form);
    document.body.append(box);
    box.showModal();
  });
}

export const confirm = (title, text, accept) => dialog(title, h("p", {}, text), accept, null, { danger: true });

export function host(url) {
  try { return new URL(url).host; } catch { return url; }
}

/** The site's icon, or its first letter. */
export function icon(url) {
  const name = host(url).replace(/^www\./, "");
  const letter = () => h("span", { class: "icon letter", "aria-hidden": "true" }, name.charAt(0) || "?");
  if (!/^https?:/.test(url)) return letter();
  const img = h("img", { class: "icon", alt: "", loading: "lazy", src: "/icon?host=" + encodeURIComponent(new URL(url).hostname) });
  img.addEventListener("error", () => img.replaceWith(letter()));
  return img;
}

export function debounce(work, delay = 150) {
  let timer;
  return (...args) => { clearTimeout(timer); timer = setTimeout(() => work(...args), delay); };
}

/** Ignore answers that arrive after a newer question. */
export function latest(work) {
  let turn = 0;
  return async (...args) => {
    const own = ++turn;
    const result = await attempt(() => work(...args));
    return own === turn ? result : undefined;
  };
}

export const plural = (count, one, many = one + "s") => `${count.toLocaleString()} ${count === 1 ? one : many}`;
