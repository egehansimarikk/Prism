// Runs in a hidden view. Prism calls these functions through DevTools.
globalThis.prism = {
  setEnabled: (id, on) => chrome.management.setEnabled(id, on).then(() => true),
  // Chromium's tab number of each page, by DevTools target.
  tabs: async () => {
    const targets = await chrome.debugger.getTargets();
    return Object.fromEntries(targets.filter((t) => t.tabId !== undefined).map((t) => [t.id, t.tabId]));
  },
  send: (id, event, args) => chrome.runtime.sendMessage(id, { prism: event, args }).then(() => true, () => false),
};
