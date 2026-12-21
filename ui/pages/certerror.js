import { api, attempt, button, h, show } from "/common.js";

const query = new URLSearchParams(location.search);
const id = Number(query.get("id"));
const original = query.get("url") || "";
const info = await attempt(() => api("certerror", { id, url: original }));

const WARNING = "M1 21h22L12 2 1 21zm12-3h-2v-2h2v2zm0-4h-2v-4h2v4z";
const mark = () => {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("class", "mark");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  path.setAttribute("d", WARNING);
  svg.append(path);
  return svg;
};

const date = (seconds) => new Date(seconds * 1000).toLocaleDateString(undefined, { dateStyle: "long" });
const today = () => new Date().toLocaleDateString(undefined, { dateStyle: "long" });

/** Why Chromium refused the certificate, in plain words. */
function explanation(i) {
  const late = i.expired && i.kind !== "expired" && i.details ? ` The certificate also expired on ${date(i.details.valid_until)}.` : "";
  return reason(i) + late;
}

function reason(i) {
  const d = i.details;
  const host = i.host;
  switch (i.kind) {
    case "expired":
      return `The certificate of ${host} expired on ${date(d.valid_until)}. Today is ${today()} by your computer’s clock: if that is wrong, correct it and try again. Otherwise the owner of the site has to renew the certificate.`;
    case "not-yet-valid":
      return `The certificate of ${host} is not valid before ${date(d.valid_from)}. Today is ${today()} by your computer’s clock: if that is wrong, correct it and try again.`;
    case "date":
      return `The dates of the certificate of ${host} do not fit your computer’s clock (${today()}). Check the clock and try again.`;
    case "self-signed":
      return `The certificate of ${host} was signed by the site itself, so nobody vouches that it belongs to the site. That is normal for a device on your own network or a server under development. On any other site it can mean that someone is pretending to be it.`;
    case "untrusted":
      return `The certificate of ${host} was issued by ${d?.issuer || "an issuer"} that Prism does not trust. The site may be misconfigured, or someone may be pretending to be it.`;
    case "name": {
      const names = d?.names?.length ? d.names.slice(0, 4).join(", ") + (d.names.length > 4 ? ", …" : "") : d?.subject;
      return `The certificate is not for ${host}${names ? `, but for ${names}` : ""}. You may have reached a different site, or someone may be intercepting the connection.`;
    }
    case "revoked":
      return `The company that issued the certificate of ${host} has withdrawn it. Do not trust this site.`;
    case "pinned":
      return `${host} always uses a particular certificate, and this is not it. Someone may be pretending to be the site.`;
    case "interception":
      return `Something between you and ${host} is reading this connection, and Prism recognised it.`;
    case "weak":
      return `The certificate of ${host} uses encryption that is too weak to protect what you send.`;
    case "revocation":
      return `Prism could not check whether the certificate of ${host} has been withdrawn.`;
    default:
      return `The certificate of ${host} is not valid.`;
  }
}

const row = (label, value, mono) => [h("dt", {}, label), h("dd", { class: mono ? "mono" : "" }, value)];

function certificate(d) {
  if (!d) return null;
  return h("dl", {},
    d.subject && row("Issued to", d.subject),
    d.issuer && row("Issued by", d.issuer),
    d.valid_from ? row("Valid from", date(d.valid_from)) : null,
    d.valid_until ? row("Valid until", date(d.valid_until)) : null,
    d.sha256 && row("SHA-256", d.sha256, true));
}

const hostOf = (url) => { try { return new URL(url).host; } catch { return url; } };

function back() {
  if (history.length > 1) history.back();
  else location.replace("prism://newtab/");
}

if (!info || info.gone) {
  // After a restart the number is gone; the address in the query is all that is left.
  show(h("main", {},
    mark(),
    h("h1", {}, "This warning is out of date"),
    h("p", { class: "lead" }, original ? `Prism no longer has what it needs to explain the problem with ${hostOf(original)}.` : "There is nothing to show here."),
    h("div", { class: "actions" },
      original ? button("Try again", () => location.replace(original), "primary") : null,
      button("Go back", back, original ? "" : "primary"))));
} else {
  const unsafe = h("div", { class: "advanced" },
    h("p", { class: "muted" }, `Chromium reported ${info.code}.`),
    certificate(info.details),
    info.can_continue
      ? [
          h("p", { class: "risk" }, `If you continue, what you send to ${info.host} and what it sends back can be read or changed by others on the network. Prism remembers this choice for ${info.host} with this certificate only until you quit it.`),
          h("div", { class: "actions" },
            button(`Continue to ${info.host} (unsafe)`, async () => {
              const { url } = await api("certerror/continue", { id, url: original });
              location.replace(url);
            }, "text danger")),
        ]
      : h("p", { class: "risk" }, `${info.host} insists on a valid certificate, so Prism cannot let you continue.`));
  show(h("main", {},
    mark(),
    h("h1", {}, "Your connection is not private"),
    h("p", { class: "lead" }, `Prism stopped the connection to ${info.host}, so that nothing you type there can be read by others.`),
    h("p", { class: "why", role: "alert" }, explanation(info)),
    h("div", { class: "actions" }, button("Go back", back, "primary")),
    h("details", {}, h("summary", {}, "Advanced"), unsafe)));
  document.querySelector(".actions button")?.focus();
}
