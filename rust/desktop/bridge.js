// window.desktopBridge for the Tauri shell. The member list and calling style
// (sync / async / event / object) come from bridge-spec.json, generated from
// upstream's Electron preload, so the web UI sees the same API it sees in Electron.
// Async members go to the Rust `bridge_call` command; members Rust does not
// implement yet reject with an error naming the member.
(() => {
  const { snapshot, spec } = window.__RSCODE__;
  const tauri = window.__TAURI_INTERNALS__;

  const invoke = (method, args) => tauri.invoke("bridge_call", { method, args });

  const listen = (event, listener) => {
    let stopped = false;
    let unlisten;
    window.__TAURI__.event
      .listen(event, (e) => listener(e.payload))
      .then((fn) => (stopped ? fn() : (unlisten = fn)));
    return () => {
      stopped = true;
      if (unlisten) unlisten();
    };
  };

  let fullscreen = snapshot.windowFullscreen === true;
  listen("bridge://onWindowFullscreenStateChange", (value) => {
    if (typeof value === "boolean") fullscreen = value;
  });

  const sync = {
    getAppBranding: () => snapshot.appBranding,
    getRelayTelemetryEnabled: () => snapshot.relayTelemetryEnabled,
    getClientPlatform: () => "darwin",
    getPrimaryPasteEnabled: () => true,
    getSystemLocale: () => snapshot.systemLocale,
    getPreferredSystemLanguages: () => snapshot.preferredSystemLanguages,
    getLocalEnvironmentBootstraps: () => snapshot.localEnvironmentBootstraps,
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
      bridge[member.name] = (listener) => listen(`bridge://${member.name}`, listener);
    } else if (member.kind === "async") {
      bridge[member.name] = (...args) => invoke(member.name, args);
    } else if (member.kind === "object") {
      const group = {};
      for (const sub of member.members) {
        const id = `${member.name}.${sub.name}`;
        group[sub.name] =
          sub.kind === "event" ? (listener) => listen(`bridge://${id}`, listener) : (...args) => invoke(id, args);
      }
      bridge[member.name] = Object.freeze(group);
    }
  }

  // Native buttons need room on macOS; the upstream preload reserves the same inset.
  const syncInset = () => document.documentElement.style.setProperty("--desktop-window-controls-inset", "90px");
  window.addEventListener("DOMContentLoaded", syncInset, { once: true });

  Object.defineProperty(window, "desktopBridge", { value: Object.freeze(bridge), enumerable: true });
})();
