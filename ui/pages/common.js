// Shared by Prism's own pages.

const token = document.querySelector('meta[name="prism-token"]').content;

export async function api(call, body) {
  const ask = () => fetch("/api/" + call, { method: "POST", headers: { "X-Prism-Token": token }, body: JSON.stringify(body ?? {}) });
  let answer = await ask();
  // A new tab's first call can arrive while the tab still counts as showing its previous address.
  for (let wait = 25; answer.status === 403 && wait < 1000; wait *= 2) {
    await new Promise((resolve) => setTimeout(resolve, wait));
    answer = await ask();
  }
  const value = await answer.json().catch(() => ({}));
  if (!answer.ok) throw Object.assign(new Error(value.error || "Prism did not answer."), { status: answer.status, need: value.need, wait: value.wait });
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

/** Run an action; a failure is shown, not thrown. One without a message is the user changing their mind. */
export async function attempt(work) {
  try { return await work(); } catch (error) { if (error.message) toast(error.message); return undefined; }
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

/** Minutes and seconds, rounded up. */
export function clock(ms) {
  const seconds = Math.ceil(ms / 1000);
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

/**
 * A dialog; `save` returns false to keep it open. Resolves to whether it was accepted.
 * `wait`, here or on what `save` throws: milliseconds that must pass before it can be accepted.
 */
export function dialog(title, body, accept, save, { wide, danger, wait } = {}) {
  return new Promise((resolve) => {
    let accepted = false, end = 0, ticking;
    const problem = h("p", { class: "error", role: "alert" });
    // Apart from the alert, which would be read aloud again every second.
    const left = h("p", { class: "error", role: "timer", hidden: true });
    const tick = () => {
      const ms = end - performance.now();
      submit.disabled = ms > 0;
      left.hidden = ms <= 0;
      if (ms <= 0) { problem.textContent = ""; return; }
      left.textContent = `Try again in ${clock(ms)}.`;
      ticking = setTimeout(tick, Math.max(50, ms % 1000 || 1000));
    };
    const hold = (ms) => { clearTimeout(ticking); end = performance.now() + ms; problem.textContent = "Too many wrong master passwords."; tick(); };
    const submit = h("button", { class: "btn " + (danger ? "danger" : "primary") }, accept);
    const form = h("form", {
      class: "form",
      onsubmit: async (event) => {
        event.preventDefault();
        problem.textContent = "";
        submit.disabled = true;
        try {
          if ((await save?.()) !== false) { accepted = true; box.close(); }
        } catch (error) {
          if (error.wait) return hold(error.wait);
          problem.textContent = error.message;
        }
        submit.disabled = false;
      },
    }, body, problem, left, h("div", { class: "actions" }, h("button", { type: "button", class: "btn text", onclick: () => box.close() }, "Cancel"), submit));
    const box = h("dialog", { class: wide ? "wide" : "", onclose: () => { clearTimeout(ticking); box.remove(); resolve(accepted); } }, h("h2", {}, title), form);
    document.body.append(box);
    box.showModal();
    if (wait) hold(wait);
  });
}

/**
 * An api() call about saved passwords, which may first want to know who is asking. The
 * system's own question is part of the call; the master password is asked for here.
 */
export async function guarded(call, body) {
  try { return await api(call, body); } catch (error) {
    let answer;
    if (error.need === "master") {
      const master = h("input", { type: "password", autocomplete: "off", required: true });
      if (await dialog("Unlock your passwords", [h("p", { class: "muted" }, "Confirm that it is you."), field("Master password", master)], "Unlock",
        async () => { answer = await api(call, { ...body, master: master.value }); }, { wait: error.wait })) return answer;
      throw new Error("");
    }
    if (error.need === "setup") {
      await dialog("Set a master password first", h("p", {}, error.message), "Open Settings", () => api("passwords/settings"));
      throw new Error("");
    }
    throw error;
  }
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
