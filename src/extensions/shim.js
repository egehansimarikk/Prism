// Added by Prism to the extensions it installs. Chromium's tabs and windows
// APIs describe Chromium's own tab strip, which Prism does not have; these
// replacements ask Prism instead. Everything else is left as it is.
(function () {
  "use strict";
  var api = globalThis.chrome;
  if (!api || !api.runtime || !api.runtime.id || globalThis.__prismShim) return;
  Object.defineProperty(globalThis, "__prismShim", { value: true });
  var HELPER = "__HELPER__";

  function call(method, body) {
    return fetch("prism-bridge://bridge/" + method, { method: "POST", body: JSON.stringify(body || {}) })
      .then(function (r) { return r.json(); })
      .then(function (r) { if (r.error) throw new Error(r.error); return r.result; });
  }
  // Chrome's convention: a trailing callback, or a promise.
  function replace(object, name, fn) {
    if (!object) return;
    var wrapped = function () {
      var args = Array.prototype.slice.call(arguments), callback = null;
      if (typeof args[args.length - 1] === "function") callback = args.pop();
      var promise = fn.apply(null, args);
      if (!callback) return promise;
      promise.then(callback, function (e) { console.warn("Prism:", name, e.message); callback(); });
    };
    try { object[name] = wrapped; } catch (e) {}
    if (object[name] !== wrapped) {
      try { Object.defineProperty(object, name, { value: wrapped, configurable: true }); } catch (e) {}
    }
  }
  function patterns(list) {
    return (Array.isArray(list) ? list : [list]).map(function (p) {
      if (p === "<all_urls>") return /^(https?|file|ftp):/;
      var m = /^(\*|https?|file|ftp|chrome-extension):\/\/([^/]*)(\/.*)$/.exec(p);
      if (!m) throw new Error("Invalid url pattern '" + p + "'");
      var esc = function (s) { return s.replace(/[.+?^${}()|[\]\\]/g, "\\$&"); };
      var host = m[2] === "*" ? "[^/]*" : m[2].indexOf("*.") === 0 ? "(?:[^/]*\\.)?" + esc(m[2].slice(2)) : esc(m[2]);
      return new RegExp("^" + (m[1] === "*" ? "https?" : m[1]) + "://" + host + "(?::\\d+)?" + esc(m[3]).replace(/\*/g, ".*") + "$");
    });
  }
  function query(q) {
    q = q || {};
    return call("tabs").then(function (tabs) {
      var urls = q.url ? patterns(q.url) : null;
      return tabs.filter(function (t) {
        if (urls && !(t.url && urls.some(function (u) { return u.test(t.url); }))) return false;
        if (q.windowId !== undefined && q.windowId !== -2 && q.windowId !== t.windowId) return false;
        return ["active", "pinned", "audible", "highlighted", "status", "index", "discarded"].every(function (k) {
          return q[k] === undefined || q[k] === t[k];
        }) && (q.muted === undefined || q.muted === t.mutedInfo.muted);
      });
    });
  }
  var active = function () { return query({ active: true }).then(function (t) { return t[0]; }); };
  function target(id) { return id === undefined || id === null ? active().then(function (t) { return t.id; }) : Promise.resolve(id); }

  var tabs = api.tabs;
  replace(tabs, "query", query);
  replace(tabs, "get", function (id) {
    return query({}).then(function (all) {
      var found = all.filter(function (t) { return t.id === id; })[0];
      if (!found) throw new Error("No tab with id: " + id + ".");
      return found;
    });
  });
  replace(tabs, "create", function (o) { return call("create", o); });
  replace(tabs, "update", function (id, o) {
    if (typeof id === "object" && id) { o = id; id = null; }
    return target(id).then(function (id) { return call("update", { id: id, change: o }); });
  });
  replace(tabs, "remove", function (ids) { return call("remove", { ids: [].concat(ids) }); });
  replace(tabs, "reload", function (id) {
    return target(typeof id === "object" ? null : id).then(function (id) { return call("reload", { id: id }); });
  });
  replace(tabs, "duplicate", function (id) { return call("duplicate", { id: id }); });
  replace(tabs, "getSelected", active);

  var windowOf = function (o) {
    return (o && o.populate ? query({}) : Promise.resolve(undefined)).then(function (t) {
      return { id: 1, focused: true, type: "normal", state: "normal", incognito: false, alwaysOnTop: false, left: 0, top: 0, width: 1280, height: 800, tabs: t };
    });
  };
  var windows = api.windows;
  replace(windows, "getCurrent", windowOf);
  replace(windows, "getLastFocused", windowOf);
  replace(windows, "get", function (id, o) { return windowOf(o); });
  replace(windows, "getAll", function (o) { return windowOf(o).then(function (w) { return [w]; }); });
  replace(windows, "update", function () { return windowOf(); });
  replace(windows, "create", function (o) {
    var urls = [].concat((o && o.url) || []);
    return Promise.all(urls.map(function (u) { return call("create", { url: u, active: true }); })).then(function (t) {
      return windowOf().then(function (w) { w.tabs = t; return w; });
    });
  });

  replace(api.runtime, "openOptionsPage", function () { return call("options"); });

  // Chromium would open the uninstall page in a window of its own, outside
  // Prism. None is kept; an address set earlier is cleared.
  var setUninstallURL = api.runtime.setUninstallURL;
  replace(api.runtime, "setUninstallURL", function () {
    return Promise.resolve(setUninstallURL.call(api.runtime, "")).catch(function () {});
  });

  var action = api.action;
  if (action) {
    ["setBadgeText", "setPopup", "setTitle"].forEach(function (name) {
      var original = action[name];
      if (typeof original !== "function") return;
      replace(action, name, function (o) {
        call("action", { name: name, details: o }).catch(function () {});
        return Promise.resolve(original.call(action, o)).catch(function () {});
      });
    });
    replace(action, "openPopup", function () { return call("popup"); });
  }

  // Events Chromium cannot send because the change happens in Prism.
  var listeners = { clicked: [] };
  function event(object, name, key) {
    if (!object || !object[name]) return;
    var native = object[name], add = native.addListener, remove = native.removeListener, has = native.hasListener;
    var list = listeners[key] = [];
    var own = {
      addListener: function (fn) {
        if (list.indexOf(fn) < 0) list.push(fn);
        if (list.length === 1) call("listen", { event: key }).catch(function () {});
        // Registering natively too lets Chromium start the worker for it.
        try { add.apply(native, arguments); } catch (e) {}
      },
      removeListener: function (fn) {
        var i = list.indexOf(fn);
        if (i >= 0) list.splice(i, 1);
        try { remove.call(native, fn); } catch (e) {}
      },
      hasListener: function (fn) { return list.indexOf(fn) >= 0 || has.call(native, fn); },
      hasListeners: function () { return list.length > 0; }
    };
    try { Object.defineProperty(object, name, { value: own, configurable: true }); } catch (e) {
      Object.keys(own).forEach(function (k) { try { native[k] = own[k]; } catch (e) {} });
    }
  }
  event(action, "onClicked", "clicked");
  event(tabs, "onActivated", "activated");
  event(tabs, "onUpdated", "updated");
  event(tabs, "onCreated", "created");
  event(tabs, "onRemoved", "removed");

  // A service worker must register this at once so that a message can wake it.
  if (typeof document === "undefined" && api.runtime.onMessageExternal) {
    api.runtime.onMessageExternal.addListener(function (message, sender, reply) {
      if (!sender || sender.id !== HELPER || !message || !message.prism) return;
      (listeners[message.prism] || []).slice().forEach(function (fn) {
        try { fn.apply(null, message.args || []); } catch (e) { console.error(e); }
      });
      reply(true);
    });
  }
})();
