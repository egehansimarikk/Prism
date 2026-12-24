// Runs in the page's own world: Chromium does not tell Prism when a page calls
// window.focus(), as pages do when one of their notifications is clicked.
(() => {
  const original = window.focus;
  window.focus = function focus() {
    document.dispatchEvent(new CustomEvent("__MEDIA_EVENT__-focus"));
    return original.call(window);
  };
})();
