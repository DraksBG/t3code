// Runs bridge.js against minimal fakes of window/document/Tauri and checks the
// behaviour the shell depends on.   node rust/desktop/bridge.test.mjs
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

const dir = new URL(".", import.meta.url);
const source = readFileSync(new URL("bridge.js", dir), "utf8");
const spec = JSON.parse(readFileSync(new URL("bridge-spec.json", dir), "utf8"));

function load() {
  const invokes = [];
  const listens = [];
  const handlers = {};
  const on = (target) => (type, fn) => ((handlers[`${target}:${type}`] ??= []).push(fn));
  const window = {
    isSecureContext: true,
    crypto: globalThis.crypto,
    WebSocket: function WebSocket() {},
    addEventListener: on("window"),
    __TAURI_INTERNALS__: { invoke: (cmd, args) => (invokes.push([cmd, args]), Promise.resolve(true)) },
    __TAURI__: {
      event: { listen: (name, fn) => (listens.push([name, fn]), Promise.resolve(() => {})) },
      window: { getCurrentWindow: () => ({ startDragging() {}, toggleMaximize() {} }) },
    },
  };
  const document = { addEventListener: on("document"), documentElement: { style: { setProperty() {} } }, querySelectorAll: () => [] };
  const location = { href: "rscode://localhost/threads/1", origin: "rscode://localhost" };
  const config = {
    snapshot: { localEnvironmentBootstraps: [{ id: "primary", bootstrapToken: "old" }], windowFullscreen: false },
    spec,
  };
  globalThis.Element = class {};
  window.Object = Object;
  // bridge.js defines window.desktopBridge via Object.defineProperty.
  // A stub timer: the shim's rate-limit interval would keep Node alive.
  const setInterval = () => 0;
  new Function("__RSCODE_CONFIG__", "window", "document", "location", "Element", "setInterval", source)(
    config, window, document, location, globalThis.Element, setInterval,
  );
  return { bridge: window.desktopBridge, invokes, listens, handlers, window };
}

function anchor(href, attrs = {}) {
  const el = new globalThis.Element();
  el.href = href;
  el.target = attrs.target ?? "";
  el.hasAttribute = (name) => name in attrs;
  el.closest = (sel) => (sel === "a[href]" ? el : null);
  return el;
}

function click(handlers, target, button = 0) {
  let prevented = false;
  const event = { target, button, defaultPrevented: false, preventDefault: () => (prevented = true) };
  for (const fn of handlers["document:click"]) fn(event);
  return prevented;
}

{
  const { invokes, handlers } = load();
  const startup = invokes.find(([cmd]) => cmd === "bridge_log");
  assert.match(startup[1].message, /secureContext=true cryptoSubtle=true/, "startup diagnostics are logged");
  for (const fn of handlers["window:unhandledrejection"]) fn({ reason: new Error("boom") });
  assert.match(invokes.at(-1)[1].message, /unhandled rejection: Error: boom/);
}

{
  const { bridge } = load();
  const names = spec.map((m) => m.name);
  assert.deepEqual(Object.keys(bridge).sort(), [...names].sort(), "every upstream member exists");
  assert.equal(bridge.getPathForFile({}), "", "no path instead of throwing");
  assert.equal(bridge.getClientPlatform(), "darwin");
}

{
  const { bridge, invokes, listens } = load();
  bridge.webLinks.setReady(true);
  assert.deepEqual(invokes.at(-1), ["bridge_call", { method: "webLinks.setReady", args: [true] }]);
  bridge.webLinks.onOpen(() => {});
  assert.equal(listens.at(-1)[0], "bridge://webLinks/onOpen", "Tauri event names cannot contain '.'");
  for (const [name] of listens) assert.match(name, /^[A-Za-z0-9\-/:_]+$/);
}

{
  const { bridge, listens } = load();
  const refresh = listens.find(([name]) => name === "bridge://rscode/localEnvironmentBootstraps")[1];
  refresh({ payload: [{ id: "primary", bootstrapToken: "new" }] });
  assert.equal(bridge.getLocalEnvironmentBootstraps()[0].bootstrapToken, "new", "rotated tokens reach the page");
}

{
  const { handlers, invokes } = load();
  assert.equal(click(handlers, anchor("https://example.com/docs")), true, "external link is stopped");
  assert.deepEqual(invokes.at(-1), ["bridge_call", { method: "openExternal", args: ["https://example.com/docs"] }]);
  const before = invokes.length;
  assert.equal(click(handlers, anchor("rscode://localhost/settings")), false, "app links navigate normally");
  assert.equal(click(handlers, anchor("https://example.com", { target: "_blank" })), false, "_blank goes to the new-window handler");
  assert.equal(click(handlers, anchor("https://example.com/file.zip", { download: "" })), false, "downloads are left alone");
  assert.equal(invokes.length, before);
}

console.log("bridge.js tests ok");
