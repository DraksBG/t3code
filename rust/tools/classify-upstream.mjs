#!/usr/bin/env node
// Classifies the upstream changes between two commits for the port:
// which ported Rust modules must follow, which RPC methods and desktop bridge
// members appeared or disappeared, and which desktop-shell files changed.
//
//   node rust/tools/classify-upstream.mjs <old-sha> <new-sha> [--json]
//
// Exit code 0 always; the report says whether port work is needed.

import { execFileSync } from "node:child_process";
import { readFileSync, existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const rustDir = join(dirname(fileURLToPath(import.meta.url)), "..");
const repo = join(rustDir, "..");
const [oldSha, newSha] = process.argv.slice(2).filter((a) => !a.startsWith("--"));
if (!oldSha || !newSha) {
  console.error("usage: classify-upstream.mjs <old-sha> <new-sha> [--json]");
  process.exit(2);
}

const git = (...args) => execFileSync("git", args, { cwd: repo, encoding: "utf8", maxBuffer: 64 << 20 });
const sha = (ref) => git("rev-parse", ref).trim();
const [oldResolved, newResolved] = [sha(oldSha), sha(newSha)];
const changed = git("diff", "--name-only", `${oldSha}..${newSha}`).split("\n").filter(Boolean);

const portedPath = join(rustDir, "parity/ported-sources.json");
const ported = existsSync(portedPath) ? JSON.parse(readFileSync(portedPath, "utf8")) : {};

const portTasks = [];
for (const [rustModule, sources] of Object.entries(ported)) {
  const hits = changed.filter((file) => sources.some((src) => (src.endsWith("/") ? file.startsWith(src) : file === src)));
  if (hits.length) portTasks.push({ rustModule, files: hits });
}

// Compare method tables and bridge members at both commits without checking them out.
const at = (sha, path) => {
  try {
    return git("show", `${sha}:${path}`);
  } catch {
    return "";
  }
};
const methodNames = (source, marker) => {
  const start = source.indexOf(marker);
  if (start < 0) return [];
  const block = source.slice(start, source.indexOf("\n}", start));
  return [...block.matchAll(/^\s*[A-Za-z0-9_]+:\s*"([^"]+)"/gm)].map((m) => m[1]);
};
const methods = (sha) => [
  ...methodNames(at(sha, "packages/contracts/src/rpc.ts"), "export const WS_METHODS = {"),
  ...methodNames(at(sha, "packages/contracts/src/orchestrationV2.ts"), "export const ORCHESTRATION_V2_WS_METHODS = {"),
];
const bridgeMembers = (sha) => {
  const src = at(sha, "packages/contracts/src/ipc.ts");
  const start = src.indexOf("export interface DesktopBridge {");
  if (start < 0) return [];
  const block = src.slice(start, src.indexOf("\n}", start));
  return [...block.matchAll(/^ {2}([a-zA-Z]+)\??\s*[:(]/gm)].map((m) => m[1]);
};
const diff = (before, after) => ({
  added: after.filter((x) => !before.includes(x)),
  removed: before.filter((x) => !after.includes(x)),
});

const report = {
  range: `${oldResolved.slice(0, 10)}..${newResolved.slice(0, 10)}`,
  changedFiles: changed.length,
  portTasks,
  rpcMethods: diff(methods(oldSha), methods(newSha)),
  bridgeMembers: diff(bridgeMembers(oldSha), bridgeMembers(newSha)),
  desktopShellFiles: changed.filter((f) => f.startsWith("apps/desktop/src/") && !/\.test\.tsx?$/.test(f)),
  migrations: changed.filter((f) => f.startsWith("apps/server/src/persistence/Migrations/")),
  touchesRust: changed.filter((f) => f.startsWith("rust/")),
};
report.needsPortWork =
  report.portTasks.length > 0 ||
  report.bridgeMembers.added.length > 0 ||
  report.bridgeMembers.removed.length > 0 ||
  report.desktopShellFiles.length > 0;

if (process.argv.includes("--json")) {
  process.stdout.write(JSON.stringify(report, null, 2) + "\n");
  process.exit(0);
}

const list = (items) => (items.length ? items.map((i) => `- \`${i}\``).join("\n") : "- none");
console.log(`# Upstream sync ${report.range}

${report.changedFiles} files changed. Port work needed: **${report.needsPortWork ? "yes" : "no"}**.

## Ported Rust modules that must follow
${report.portTasks.length ? report.portTasks.map((t) => `- \`${t.rustModule}\`: ${t.files.map((f) => `\`${f}\``).join(", ")}`).join("\n") : "- none"}

## RPC methods (new ones run on Node via the gateway automatically)
Added:
${list(report.rpcMethods.added)}
Removed:
${list(report.rpcMethods.removed)}

## Desktop bridge members (the Tauri shell must follow)
Added:
${list(report.bridgeMembers.added)}
Removed:
${list(report.bridgeMembers.removed)}

## Desktop shell files changed (compare with the Rust shell)
${list(report.desktopShellFiles)}

## Database migrations
${list(report.migrations)}
${report.touchesRust.length ? `\n## Warning: upstream touched rust/\n${list(report.touchesRust)}\n` : ""}`);
