#!/usr/bin/env node
// Derives the shape of window.desktopBridge from upstream's Electron preload so
// the Tauri shim exposes exactly the same members with the same calling style.
//
//   node rust/tools/bridge-spec.mjs           write rust/desktop/bridge-spec.json
//   node rust/tools/bridge-spec.mjs --check   exit 1 if the spec is stale

import { readFileSync, writeFileSync, existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const rustDir = join(dirname(fileURLToPath(import.meta.url)), "..");
const preload = readFileSync(join(rustDir, "../apps/desktop/src/preload.ts"), "utf8");
const start = preload.indexOf('contextBridge.exposeInMainWorld("desktopBridge"');
if (start < 0) throw new Error("desktopBridge expose call not found in preload.ts");
const src = preload.slice(start);

const isEvent = (name) => /^on[A-Z]/.test(name);

function members(body, indent) {
  const re = new RegExp(`^ {${indent}}([a-zA-Z]+)\\s*[:(]`, "gm");
  const found = [...body.matchAll(re)].map((m) => ({ name: m[1], at: m.index }));
  return found.map((m, i) => ({ name: m.name, body: body.slice(m.at, found[i + 1]?.at ?? body.length) }));
}

// Synchronous in Electron (sendSync, webUtils, webFrame or a preload-cached value).
const SYNC_MARKERS = [/sendSync/, /webUtils\./, /webFrame\./, /=>\s*clientPlatform/, /=>\s*primaryPasteEnabled/, /=>\s*\{\s*if \(cachedLocalEnvironmentEnabled/];

const spec = members(src, 2).map(({ name, body }) => {
  if (/^ {2}[a-zA-Z]+:\s*\{/.test(body)) {
    return {
      name,
      kind: "object",
      members: members(body, 4).map((m) => ({ name: m.name, kind: isEvent(m.name) ? "event" : "async" })),
    };
  }
  if (isEvent(name)) return { name, kind: "event" };
  const firstStatement = body.split("\n").slice(0, 4).join("\n");
  return { name, kind: SYNC_MARKERS.some((re) => re.test(firstStatement)) ? "sync" : "async" };
});

const out = join(rustDir, "desktop/bridge-spec.json");
const json = JSON.stringify(spec, null, 2) + "\n";
if (process.argv.includes("--check")) {
  if (!existsSync(out) || readFileSync(out, "utf8") !== json) {
    console.error("rust/desktop/bridge-spec.json is stale; run node rust/tools/bridge-spec.mjs");
    process.exit(1);
  }
  process.exit(0);
}
writeFileSync(out, json);
const counts = spec.reduce((acc, m) => ({ ...acc, [m.kind]: (acc[m.kind] ?? 0) + 1 }), {});
console.log(`wrote rust/desktop/bridge-spec.json: ${spec.length} members`, counts);
