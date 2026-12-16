// Runs in the page's own world: remembers the handlers a player registers with
// navigator.mediaSession (next, previous, play, pause, seek), so that media
// keys and the desktop's player controls can reach them.
(() => {
  const session = navigator.mediaSession;
  if (!session) return;
  const handlers = {};
  const announced = new Set(["nexttrack", "previoustrack", "seekto", "seekforward", "seekbackward"]);
  const original = MediaSession.prototype.setActionHandler;
  MediaSession.prototype.setActionHandler = function setActionHandler(action, handler) {
    handlers[action] = handler;
    if (announced.has(action)) {
      document.dispatchEvent(new CustomEvent("__MEDIA_EVENT__-has", { detail: action + (handler ? "+" : "-") }));
    }
    return original.call(this, action, handler);
  };
  // Detail: "action" or "action:seconds". Answered with `-did` when the page handled it.
  document.addEventListener("__MEDIA_EVENT__-do", (event) => {
    const [action, value] = String(event.detail).split(":");
    const handler = handlers[action];
    if (typeof handler !== "function") return;
    try {
      handler(value === undefined ? { action } : { action, seekTime: Number(value) });
      document.dispatchEvent(new CustomEvent("__MEDIA_EVENT__-did"));
    } catch (_) {
      // A broken handler must not break the controls; the element is driven directly.
    }
  });
})();
