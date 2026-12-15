// Runs in the page's own world: remembers the "next track" and "previous
// track" handlers a player registers, so that media keys can reach them.
(() => {
  const session = navigator.mediaSession;
  if (!session) return;
  const handlers = {};
  const original = MediaSession.prototype.setActionHandler;
  MediaSession.prototype.setActionHandler = function setActionHandler(action, handler) {
    handlers[action] = handler;
    const name = "__MEDIA_EVENT__";
    if (action === "nexttrack" || action === "previoustrack") {
      document.dispatchEvent(new CustomEvent(name + "-has", { detail: action + (handler ? "+" : "-") }));
    }
    return original.call(this, action, handler);
  };
  document.addEventListener("__MEDIA_EVENT__-do", (event) => {
    const handler = handlers[event.detail];
    if (typeof handler === "function") handler({ action: event.detail });
  });
})();
