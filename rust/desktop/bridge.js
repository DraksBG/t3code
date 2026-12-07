// window.desktopBridge for the Tauri shell. The member list and calling style
// (sync / async / event / object) come from bridge-spec.json, generated from
// upstream's Electron preload, so the web UI sees the same API it sees in Electron.
// Async members go to the Rust `bridge_call` command; members Rust does not
// implement yet reject with an error naming the member.
//
// main.rs wraps this file in a block that only runs on rscode://localhost and
// declares `__RSCODE_CONFIG__` there, so the config never becomes a global.
(() => {
  const { snapshot, spec } = __RSCODE_CONFIG__;
  const tauri = window.__TAURI_INTERNALS__;

  const invoke = (method, args) => tauri.invoke("bridge_call", { method, args });

  // Diagnostics: console errors/warnings and uncaught errors go to
  // ~/.rscode/logs/webview.log (rate-limited), so UI failures leave evidence.
  const describe = (value) => {
    if (value instanceof Error) return `${value.name}: ${value.message}\n${value.stack ?? ""}`;
    if (typeof value === "string") return value;
    try {
      return JSON.stringify(value);
    } catch {
      return String(value);
    }
  };
  let budget = 300;
  setInterval(() => (budget = 300), 60_000);
  const report = (level, parts) => {
    if (budget-- <= 0) return;
    try {
      tauri.invoke("bridge_log", { level, message: parts.map(describe).join(" ") }).catch(() => {});
    } catch {}
  };
  for (const level of ["error", "warn"]) {
    const original = console[level].bind(console);
    console[level] = (...args) => {
      report(level, args);
      original(...args);
    };
  }
  window.addEventListener("error", (event) => report("error", [event.message, event.error ?? `${event.filename}:${event.lineno}`]));
  window.addEventListener("unhandledrejection", (event) => report("error", ["unhandled rejection:", event.reason]));
  report("info", [
    `startup ${location.href} secureContext=${window.isSecureContext} cryptoSubtle=${Boolean(window.crypto && window.crypto.subtle)} WebSocket=${typeof window.WebSocket}`,
  ]);

  // Tauri event names allow only [A-Za-z0-9-/:_], so groups use "/" instead of ".".
  const eventName = (member) => `bridge://${member.replace(/\./g, "/")}`;
  const listen = (member, listener) => {
    let stopped = false;
    let unlisten;
    window.__TAURI__.event
      .listen(eventName(member), (e) => listener(e.payload))
      .then((fn) => (stopped ? fn() : (unlisten = fn)))
      .catch((error) => console.error(`rscode: could not listen for ${member}`, error));
    return () => {
      stopped = true;
      if (unlisten) unlisten();
    };
  };

  let fullscreen = snapshot.windowFullscreen === true;
  listen("onWindowFullscreenStateChange", (value) => {
    if (typeof value === "boolean") fullscreen = value;
  });
  // Bootstrap tokens rotate every 12 hours; Rust pushes fresh ones.
  let bootstraps = snapshot.localEnvironmentBootstraps;
  listen("rscode.localEnvironmentBootstraps", (value) => {
    if (Array.isArray(value)) bootstraps = value;
  });

  const sync = {
    getAppBranding: () => snapshot.appBranding,
    getRelayTelemetryEnabled: () => snapshot.relayTelemetryEnabled,
    // WKWebView does not expose paths of dropped files. An empty path makes the
    // web UI fall back exactly as it does when Electron has no path.
    getPathForFile: () => "",
    getClientPlatform: () => "darwin",
    getPrimaryPasteEnabled: () => true,
    getSystemLocale: () => snapshot.systemLocale,
    getPreferredSystemLanguages: () => snapshot.preferredSystemLanguages,
    getLocalEnvironmentBootstraps: () => bootstraps,
    getLocalEnvironmentEnabled: () => snapshot.localEnvironmentEnabled,
    getWindowFullscreenState: () => fullscreen,
    getWindowZoomFactor: () => 1,
  };

  const notImplemented = (name) => () => {
    throw new Error(`rscode: desktopBridge.${name} is not implemented yet`);
  };

  const bridge = {};
  for (const member of spec) {
    if (member.kind === "sync") {
      bridge[member.name] = sync[member.name] ?? notImplemented(member.name);
    } else if (member.kind === "event") {
      bridge[member.name] = (listener) => listen(member.name, listener);
    } else if (member.kind === "async") {
      bridge[member.name] = (...args) => invoke(member.name, args);
    } else if (member.kind === "object") {
      const group = {};
      for (const sub of member.members) {
        const id = `${member.name}.${sub.name}`;
        group[sub.name] = sub.kind === "event" ? (listener) => listen(id, listener) : (...args) => invoke(id, args);
      }
      bridge[member.name] = Object.freeze(group);
    }
  }

  // Native buttons need room on macOS; the upstream preload reserves the same inset.
  const syncInset = () => document.documentElement.style.setProperty("--desktop-window-controls-inset", "90px");
  window.addEventListener("DOMContentLoaded", syncInset, { once: true });

  // WKWebView ignores -webkit-app-region, so drag the window from the regions
  // upstream marks (index.css .drag-region and the [-webkit-app-region:drag]
  // utility) minus their no-drag controls. No-drag overlays can be
  // pointer-events-none, so they are hit-tested by geometry, not event target.
  const DRAG = ".drag-region, [class*='app-region:drag']";
  const NO_DRAG_TARGET = "button, input, textarea, select, a, [contenteditable='true']";
  const NO_DRAG_ZONE = "[class*='no-drag'], [data-drag-region-clipped-no-drag]";
  const inNoDragZone = (x, y) =>
    [...document.querySelectorAll(NO_DRAG_ZONE)].some((el) => {
      const r = el.getBoundingClientRect();
      return x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
    });
  window.addEventListener("mousedown", (event) => {
    if (event.button !== 0 || !(event.target instanceof Element)) return;
    if (!event.target.closest(DRAG) || event.target.closest(NO_DRAG_TARGET)) return;
    if (inNoDragZone(event.clientX, event.clientY)) return;
    const win = window.__TAURI__.window.getCurrentWindow();
    if (event.detail === 2) {
      win.toggleMaximize();
    } else {
      win.startDragging();
    }
  });

  // Main-frame links to other origins open in the browser, as Electron's
  // will-navigate guard does. target=_blank links reach Rust's new-window
  // handler instead; Rust's page-load guard catches anything else.
  const openOutside = (event) => {
    if (event.defaultPrevented || !(event.target instanceof Element)) return;
    const link = event.target.closest("a[href]");
    if (!link || link.hasAttribute("download")) return;
    const url = new URL(link.href, location.href);
    if (url.origin === location.origin || !/^https?:$/.test(url.protocol)) return;
    if (link.target && link.target !== "_self") return;
    event.preventDefault();
    bridge.openExternal(url.href);
  };
  document.addEventListener("click", openOutside);
  document.addEventListener("auxclick", (event) => event.button === 1 && openOutside(event));

  Object.defineProperty(window, "desktopBridge", { value: Object.freeze(bridge), enumerable: true });
})();
