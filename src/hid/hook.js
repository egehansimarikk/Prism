// `navigator.hid` for Prism's off-screen pages. Runs in the page's own world,
// before the page's scripts. Requests go to Prism through a binding only this
// script holds; who may use which device is decided there, not here.
(() => {
  "use strict";
  const send = globalThis.__HID_BINDING__;
  // Frames without the binding (other sites' frames) get an API that offers nothing.
  delete globalThis.__HID_BINDING__;
  if (!globalThis.isSecureContext || !/^https?:$/.test(location.protocol) || !globalThis.Navigator) return;

  const { stringify, parse } = JSON;
  const Data = Uint8Array;
  const View = DataView;
  const activation = navigator.userActivation;
  const pending = new Map();
  const known = new Map();
  let next = 0;

  const encode = (source) => {
    const bytes = ArrayBuffer.isView(source)
      ? new Data(source.buffer, source.byteOffset, source.byteLength)
      : new Data(source);
    let text = "";
    for (let i = 0; i < bytes.length; i++) text += String.fromCharCode(bytes[i]);
    return btoa(text);
  };
  const decode = (text) => {
    const raw = atob(text);
    const bytes = new Data(raw.length);
    for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
    return new View(bytes.buffer);
  };
  // Only WebHID's own filter fields travel: sites hang whole product catalogues on their filters.
  const pick = (f) => ({ vendorId: f?.vendorId, productId: f?.productId, usagePage: f?.usagePage, usage: f?.usage });
  const call = (op, args) =>
    new Promise((resolve, reject) => {
      if (typeof send !== "function") {
        reject(new DOMException("WebHID is not available in this frame.", "NotSupportedError"));
        return;
      }
      const id = ++next;
      const message = stringify({ id, op, ...args });
      // Prism ignores longer messages; say so rather than never answer.
      if (message.length > 200000) {
        reject(new TypeError("The request is too large."));
        return;
      }
      pending.set(id, { resolve, reject });
      send(message);
    });

  const handlerProperty = (proto, type) => {
    const slot = new WeakMap();
    Object.defineProperty(proto, "on" + type, {
      configurable: true,
      enumerable: true,
      get() { return slot.get(this)?.fn ?? null; },
      set(fn) {
        const old = slot.get(this);
        if (old) this.removeEventListener(type, old.listener);
        if (typeof fn !== "function") { slot.delete(this); return; }
        const listener = (event) => fn.call(this, event);
        slot.set(this, { fn, listener });
        this.addEventListener(type, listener);
      },
    });
  };

  class HIDInputReportEvent extends Event {
    #init;
    constructor(type, init) { super(type); this.#init = init; }
    get device() { return this.#init.device; }
    get reportId() { return this.#init.reportId; }
    get data() { return this.#init.data; }
  }
  class HIDConnectionEvent extends Event {
    #device;
    constructor(type, init) { super(type); this.#device = init.device; }
    get device() { return this.#device; }
  }

  const invalid = (message) => Promise.reject(new DOMException(message, "InvalidStateError"));

  class HIDDevice extends EventTarget {
    #info;
    #opened = false;
    constructor(info) { super(); this.#info = info; }
    get opened() { return this.#opened; }
    get vendorId() { return this.#info.vendorId; }
    get productId() { return this.#info.productId; }
    get productName() { return this.#info.productName; }
    get collections() { return this.#info.collections; }
    async open() {
      if (this.#opened) return invalid("The device is already open.");
      await call("open", { key: this.#info.key });
      this.#opened = true;
    }
    async close() {
      this.#opened = false;
      await call("close", { key: this.#info.key });
    }
    async forget() {
      this.#opened = false;
      await call("forget", { key: this.#info.key });
      known.delete(this.#info.key);
    }
    sendReport(reportId, data) {
      if (!this.#opened) return invalid("The device is not open.");
      return call("send", { key: this.#info.key, reportId, data: encode(data) }).then(() => undefined);
    }
    sendFeatureReport(reportId, data) {
      if (!this.#opened) return invalid("The device is not open.");
      return call("set-feature", { key: this.#info.key, reportId, data: encode(data) }).then(() => undefined);
    }
    receiveFeatureReport(reportId) {
      if (!this.#opened) return invalid("The device is not open.");
      return call("get-feature", { key: this.#info.key, reportId }).then((r) => decode(r.data));
    }
    // Not for pages: state the bridge reports.
    static lost(device) { device.#opened = false; }
  }
  const lost = HIDDevice.lost;
  delete HIDDevice.lost;

  const deviceOf = (info) => {
    let device = known.get(info.key);
    if (!device) known.set(info.key, (device = new HIDDevice(info)));
    return device;
  };

  class HID extends EventTarget {
    getDevices() {
      return call("get-devices", {}).then((r) => r.devices.map(deviceOf));
    }
    requestDevice(options) {
      if (!options || !Array.isArray(options.filters)) {
        return Promise.reject(new TypeError("requestDevice needs a list of filters."));
      }
      if (activation && !activation.isActive) {
        return Promise.reject(new DOMException("Must be handling a user gesture to show a permission request.", "SecurityError"));
      }
      return call("request-device", { filters: options.filters.map(pick), exclusionFilters: (options.exclusionFilters ?? []).map(pick) })
        .then((r) => r.devices.map(deviceOf));
    }
  }
  handlerProperty(HID.prototype, "connect");
  handlerProperty(HID.prototype, "disconnect");
  handlerProperty(HIDDevice.prototype, "inputreport");

  const hid = new HID();

  Object.defineProperty(globalThis, "__HID_RECEIVE__", {
    value: (json) => {
      const message = parse(json);
      if (message.event === "input") {
        const device = known.get(message.key);
        device?.dispatchEvent(new HIDInputReportEvent("inputreport", {
          device, reportId: message.reportId, data: decode(message.data),
        }));
      } else if (message.event === "gone") {
        const device = known.get(message.key);
        if (!device) return;
        lost(device);
        known.delete(message.key);
        hid.dispatchEvent(new HIDConnectionEvent("disconnect", { device }));
      } else {
        const waiting = pending.get(message.id);
        if (!waiting) return;
        pending.delete(message.id);
        if (message.error) waiting.reject(new DOMException(message.error.message, message.error.name));
        else waiting.resolve(message.result);
      }
    },
  });

  Object.defineProperty(Navigator.prototype, "hid", { configurable: true, enumerable: true, get: () => hid });
  for (const [name, value] of Object.entries({ HID, HIDDevice, HIDInputReportEvent, HIDConnectionEvent })) {
    Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
  }
})();
