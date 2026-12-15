(function () {
  var token = document.querySelector('meta[name="prism-token"]').content;
  var template = "", look = null, wallpaper = null, sites = null, weather = null;
  var THEMES = [
    ["default", "Default Surface"], ["oled_black", "OLED Black"], ["tonal_gradient", "Tonal Gradient"],
    ["midnight", "Midnight Indigo"], ["forest_slate", "Forest Slate"], ["custom_image", "Your Image"]
  ];
  var root = document.documentElement, body = document.body;
  var $ = function (id) { return document.getElementById(id); };
  var input = $("q"), sheet = $("sheet"), dim = $("dim"), dimOut = $("dim-out");
  var tilesEl = $("tiles"), menu = $("tilemenu"), dialog = $("dialog");

  async function call(path, body) {
    var answer = await fetch("/api/" + path, { method: "POST", headers: { "X-Prism-Token": token }, body: JSON.stringify(body || {}) });
    var value = await answer.json();
    if (!answer.ok) throw new Error(value.error || "Prism did not answer.");
    return value;
  }
  function send(msg) {
    call("newtab/act", msg).then(function (data) {
      apply(data);
      // Other open New Tab pages show the change at once, not when next focused.
      if (channel) channel.postMessage("changed");
    }, function (e) { notice(e.message); refresh(); });
  }
  var channel = typeof BroadcastChannel === "function" ? new BroadcastChannel("prism-newtab") : null;
  if (channel) channel.onmessage = function () { if (!body.classList.contains("dialog-open")) refresh(); };
  var noticeTimer = 0;
  function notice(text) {
    var bar = $("notice");
    bar.textContent = text;
    bar.hidden = false;
    clearTimeout(noticeTimer);
    noticeTimer = setTimeout(function () { bar.hidden = true; }, 6000);
  }
  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  // Search
  $("f").addEventListener("submit", function (e) {
    e.preventDefault();
    var q = input.value.trim();
    if (q) location.href = template.replace("%s", encodeURIComponent(q));
  });
  // Like the omnibox, a press anywhere on the pill puts the caret in the field.
  $("field").addEventListener("mousedown", function (e) {
    if (e.target !== input) { e.preventDefault(); input.focus(); }
  });

  // ---- Shortcut tiles ----
  var PLUS = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M19 13h-6v6h-2v-6H5v-2h6V5h2v6h6z"/></svg>';
  var activeTile = null, menuOpener = null, dialogOpener = null, dialogMode = null;

  function renderSites() {
    var list = (sites && sites.tiles) || [];
    var icon = sites && sites.engine_icon;
    $("engine-icon").hidden = !icon;
    $("engine-fallback").style.display = icon ? "none" : "";
    if (icon) $("engine-icon").src = icon;
    tilesEl.textContent = "";
    var open = false;
    list.forEach(function (t, slot) {
      if (!t) { open = true; return; }
      t.slot = slot;
      tilesEl.appendChild(tileEl(t));
    });
    if (open) {
      var add = el("div", "tile");
      var box = el("div", "cardbox");
      var b = el("button", "card glass");
      b.innerHTML = PLUS;
      b.setAttribute("aria-label", "Add shortcut");
      b.addEventListener("click", function () { openDialog("add", null, b); });
      box.appendChild(b);
      add.appendChild(box);
      add.appendChild(el("span", "label", "Add shortcut"));
      tilesEl.appendChild(add);
    }
  }

  function tileEl(t) {
    var tile = el("div", "tile");
    var box = el("div", "cardbox");
    var a = el("a", "card glass");
    a.href = t.url;
    a.setAttribute("aria-label", t.label);
    var badge = function () {
      a.textContent = "";
      a.appendChild(el("span", "badge", (t.host || t.label || "?").charAt(0)));
    };
    if (t.icon) {
      var img = el("img");
      img.alt = "";
      img.addEventListener("error", badge);
      img.src = t.icon;
      a.appendChild(img);
    } else {
      badge();
    }
    var more = el("button", "more", "•••");
    more.setAttribute("aria-label", "Shortcut options for " + t.label);
    more.setAttribute("aria-haspopup", "menu");
    more.addEventListener("click", function (e) { e.preventDefault(); e.stopPropagation(); openMenu(t, more, tile); });
    box.appendChild(a);
    box.appendChild(more);
    tile.appendChild(box);
    var label = el("a", "label", t.label);
    label.href = t.url;
    label.tabIndex = -1;
    tile.appendChild(label);
    return tile;
  }

  function openMenu(t, opener, tile) {
    closeMenu();
    activeTile = t; menuOpener = opener;
    tile.classList.add("menu-open");
    $("m-pin").textContent = t.pinned ? "Unpin" : "Pin";
    var r = opener.getBoundingClientRect();
    menu.classList.add("open");
    var w = menu.offsetWidth, h = menu.offsetHeight;
    menu.style.left = Math.max(8, Math.min(r.right - w, innerWidth - w - 8)) + "px";
    menu.style.top = Math.max(8, Math.min(r.bottom + 4, innerHeight - h - 8)) + "px";
    $("m-edit").focus();
  }
  function closeMenu(restoreFocus) {
    if (!menu.classList.contains("open")) return;
    menu.classList.remove("open");
    var open = tilesEl.querySelector(".menu-open");
    if (open) open.classList.remove("menu-open");
    if (restoreFocus && menuOpener) menuOpener.focus();
    activeTile = null;
  }
  $("m-edit").addEventListener("click", function () { var t = activeTile, o = menuOpener; closeMenu(); openDialog("edit", t, o); });
  $("m-pin").addEventListener("click", function () {
    var t = activeTile; closeMenu();
    if (!t) return;
    if (t.pinned) send({ action: "shortcut-unpin", slot: t.slot });
    else send({ action: "shortcut-pin", slot: t.slot, url: t.url, title: t.label });
  });
  $("m-remove").addEventListener("click", function () {
    var t = activeTile; closeMenu();
    if (t) send({ action: "shortcut-remove", slot: t.slot, url: t.url });
  });
  document.addEventListener("click", function (e) {
    if (menu.classList.contains("open") && !menu.contains(e.target)) closeMenu();
  });
  addEventListener("resize", function () { closeMenu(); });

  function openDialog(mode, t, opener) {
    dialogMode = mode === "edit" ? t : null;
    dialogOpener = opener;
    $("dialog-title").textContent = mode === "edit" ? "Edit shortcut" : "Add shortcut";
    $("d-title").value = mode === "edit" ? t.label : "";
    $("d-url").value = mode === "edit" ? t.url : "";
    body.classList.add("dialog-open");
    dialog.removeAttribute("inert");
    $(mode === "edit" ? "d-title" : "d-url").focus();
  }
  function closeDialog() {
    body.classList.remove("dialog-open");
    dialog.setAttribute("inert", "");
    if (dialogOpener && dialogOpener.isConnected) dialogOpener.focus();
    dialogOpener = null; dialogMode = null;
  }
  dialog.addEventListener("submit", function (e) {
    e.preventDefault();
    var url = $("d-url").value.trim(), title = $("d-title").value.trim();
    if (!url) { $("d-url").focus(); return; }
    if (dialogMode) send({ action: "shortcut-pin", slot: dialogMode.slot, url: url, title: title });
    else send({ action: "shortcut-add", url: url, title: title });
    dialogOpener = null;
    closeDialog();
  });
  $("d-cancel").addEventListener("click", closeDialog);
  $("dscrim").addEventListener("click", closeDialog);

  // ---- Weather card ----
  var S = 'viewBox="0 0 24 24" aria-hidden="true"';
  var CLOUD = '<path class="w-ic-cloud" d="M7 19a4.5 4.5 0 0 1-.4-8.98A6 6 0 0 1 18 10.4 4.3 4.3 0 0 1 17.5 19z"/>';
  var SUN = function (cx, cy, r, rays) {
    var s = '<circle class="w-ic-sun" cx="' + cx + '" cy="' + cy + '" r="' + r + '" stroke-width="0"/>';
    if (rays) for (var i = 0; i < 8; i++) {
      var a = i * Math.PI / 4, c = Math.cos(a), n = Math.sin(a);
      s += '<line class="w-ic-sun" stroke-width="1.8" stroke-linecap="round" x1="' + (cx + c * (r + 2.2)).toFixed(1) + '" y1="' + (cy + n * (r + 2.2)).toFixed(1) +
           '" x2="' + (cx + c * (r + 4.4)).toFixed(1) + '" y2="' + (cy + n * (r + 4.4)).toFixed(1) + '"/>';
    }
    return s;
  };
  var MOON = function (t) { return '<path class="w-ic-moon" transform="' + t + '" d="M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5z"/>'; };
  var ICONS = {
    "clear-day": SUN(12, 12, 4.6, true),
    "clear-night": MOON(""),
    "partly-day": SUN(9, 9, 3.4, true) + CLOUD.replace('d="', 'transform="translate(1.5 1)" d="'),
    "partly-night": MOON("translate(-5 -5) scale(.8)") + CLOUD.replace('d="', 'transform="translate(1.5 1)" d="'),
    "cloudy": CLOUD,
    "fog": '<path class="w-ic-line" stroke-width="2" stroke-linecap="round" d="M4 9h13M7 13h13M4 17h13"/>',
    "drizzle": CLOUD.replace('d="', 'transform="translate(0 -3)" d="') + '<path class="w-ic-drop" stroke-width="1.8" stroke-linecap="round" d="M8 19.5v1M12 19.5v1M16 19.5v1"/>',
    "rain": CLOUD.replace('d="', 'transform="translate(0 -3)" d="') + '<path class="w-ic-drop" stroke-width="1.9" stroke-linecap="round" d="M8 18.5l-1 3M12.5 18.5l-1 3M17 18.5l-1 3"/>',
    "snow": CLOUD.replace('d="', 'transform="translate(0 -3)" d="') + '<path class="w-ic-snow" stroke-width="1.8" stroke-linecap="round" d="M8 19.5h.01M12 21h.01M16 19.5h.01"/>',
    "thunder": CLOUD.replace('d="', 'transform="translate(0 -3)" d="') + '<path class="w-ic-bolt" d="M12.5 14 9 19.5h2.8L11 23l4.5-6h-3z"/>'
  };
  function renderWeather() {
    var card = $("weather");
    var on = look.weather_enabled && weather && weather.state && weather.state !== "off";
    body.classList.toggle("has-weather", !!on);
    card.textContent = "";
    if (!on) return;
    var w = weather.w;
    if (weather.state === "ok" && w) {
      card.appendChild(el("div", "w-city", w.city));
      var main = el("div", "w-main");
      var svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
      svg.setAttribute("viewBox", "0 0 24 24");
      svg.setAttribute("aria-label", w.label);
      svg.innerHTML = ICONS[w.icon] || ICONS.cloudy;
      main.appendChild(svg);
      main.appendChild(el("span", "w-temp", w.temp + "°"));
      card.appendChild(main);
      card.appendChild(el("div", "w-range", w.high + "° / " + w.low + "°"));
    } else {
      card.appendChild(el("div", "w-city", look.weather_city));
      card.appendChild(el("div", "w-state", weather.state === "loading" ? "Loading…" : "Weather unavailable"));
    }
  }

  // ---- Theme swatches ----
  var check = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M9 16.17 4.83 12l-1.42 1.41L9 19 21 7l-1.41-1.41z"/></svg>';
  var swatches = THEMES.map(function (t) {
    var b = document.createElement("button");
    b.className = "swatch";
    b.dataset.theme = t[0];
    b.innerHTML = '<span class="chip sw-' + t[0] + '">' + check + "</span><span></span>";
    b.lastChild.textContent = t[1];
    b.addEventListener("click", function () {
      if (!look || look.theme === t[0]) return;
      look.theme = t[0];
      render();
      send({ action: "theme", theme: t[0] });
    });
    $("swatches").appendChild(b);
    return b;
  });

  function accent(prefix, a) {
    var map = { p: a.primary, op: a.on_primary, pc: a.primary_container, opc: a.on_primary_container,
                sc: a.secondary_container, osc: a.on_secondary_container };
    for (var k in map) if (map[k]) root.style.setProperty("--" + prefix + k, map[k]);
  }

  function render() {
    accent("l", look.light);
    accent("d", look.dark);
    var custom = look.theme === "custom_image" && !!wallpaper;
    body.dataset.theme = look.theme === "custom_image" && !wallpaper ? "default" : look.theme;
    body.classList.toggle("wp", custom);
    root.style.setProperty("--dim", look.dim);
    dim.value = look.dim;
    dim.style.setProperty("--fill", (look.dim / 0.85 * 100) + "%");
    dimOut.textContent = Math.round(look.dim * 100) + "%";
    dim.disabled = !wallpaper;
    $("dim-row").setAttribute("aria-disabled", String(!wallpaper));
    $("reset").disabled = !wallpaper;
    swatches.forEach(function (b) {
      b.setAttribute("aria-pressed", String(b.dataset.theme === look.theme));
      if (b.dataset.theme === "custom_image") b.hidden = !wallpaper;
    });
    $("rows-1").setAttribute("aria-pressed", String(look.rows !== 2));
    $("rows-2").setAttribute("aria-pressed", String(look.rows === 2));
    $("wx-on").checked = !!look.weather_enabled;
    $("wx-city").disabled = !look.weather_enabled;
    if (document.activeElement !== $("wx-city")) $("wx-city").value = look.weather_city;
    renderWeather();
  }

  var wallpaperSet = false;
  function setWallpaper(url) {
    url = url || null;
    if (wallpaperSet && url === wallpaper) return; // identical image: skip the decode and relayout
    wallpaperSet = true;
    wallpaper = url;
    // Only #wall carries the picture: an inherited custom property would be
    // re-resolved on every style recalc of every element.
    $("wall").style.backgroundImage = wallpaper ? 'url("' + wallpaper + '")' : "none";
    swatches.forEach(function (b) {
      if (b.dataset.theme === "custom_image") b.firstChild.style.backgroundImage = wallpaper ? 'url("' + wallpaper + '")' : "none";
    });
    render();
  }

  dim.addEventListener("input", function () {
    look.dim = Math.min(0.85, Math.max(0, parseFloat(dim.value) || 0));
    render();
  });
  dim.addEventListener("change", function () { send({ action: "dim", value: look.dim }); });
  $("choose").addEventListener("click", function () { send({ action: "choose-wallpaper" }); });
  $("reset").addEventListener("click", function () { send({ action: "reset-wallpaper" }); });
  [1, 2].forEach(function (n) {
    $("rows-" + n).addEventListener("click", function () {
      if (look.rows === n) return;
      look.rows = n;
      render();
      send({ action: "rows", value: n });
    });
  });
  function sendWeather() {
    send({ action: "weather", enabled: $("wx-on").checked, city: $("wx-city").value });
  }
  $("wx-on").addEventListener("change", function () {
    look.weather_enabled = $("wx-on").checked;
    render();
    sendWeather();
  });
  $("wx-city").addEventListener("change", function () {
    var city = $("wx-city").value.trim();
    if (!city) { $("wx-city").value = look.weather_city; return; }
    look.weather_city = city;
    sendWeather();
  });

  // Side sheet
  function openSheet(open) {
    body.classList.toggle("sheet-open", open);
    if (open) { sheet.removeAttribute("inert"); $("close").focus(); }
    else { sheet.setAttribute("inert", ""); }
  }
  $("customize").addEventListener("click", function () { openSheet(true); });
  $("close").addEventListener("click", function () { openSheet(false); $("customize").focus(); });
  $("scrim").addEventListener("click", function () { openSheet(false); });
  document.addEventListener("keydown", function (e) {
    if (e.key !== "Escape") return;
    if (menu.classList.contains("open")) closeMenu(true);
    else if (body.classList.contains("dialog-open")) closeDialog();
    else if (body.classList.contains("sheet-open")) openSheet(false);
  });

  // ---- Prism's answer ----
  var retries = 0, timer = 0;
  function apply(data) {
    template = data.template;
    look = data.look;
    weather = data.weather;
    sites = data.sites;
    setWallpaper(data.wallpaper);
    render();
    renderSites();
    // Icons or the weather are still on their way.
    clearTimeout(timer);
    if (data.pending && retries++ < 20) timer = setTimeout(refresh, Math.min(4000, 400 * retries));
    else if (!data.pending) retries = 0;
  }
  function refresh() { call("newtab").then(apply, function (e) { notice(e.message); }); }
  addEventListener("visibilitychange", function () {
    if (!document.hidden && !body.classList.contains("sheet-open") && !body.classList.contains("dialog-open")) { retries = 0; refresh(); }
  });
  refresh();
})();
