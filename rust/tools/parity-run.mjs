#!/usr/bin/env node
// Golden parity runner. Each scenario runs against a fresh upstream Node
// server twice: directly, and through the Rust gateway (with whatever methods
// are native). Normalised frames must be identical, and must match the
// recorded golden.
//
//   node rust/tools/parity-run.mjs --record           write goldens from Node
//   node rust/tools/parity-run.mjs                    check gateway == Node == golden
//   node rust/tools/parity-run.mjs --self-test        normaliser tests, no server
//
// Needs Node >= 22 (global fetch/WebSocket), a built server
// (apps/server/dist/bin.mjs) and the gateway binary (cargo build -p gateway).
// Every server gets its own temp T3 home; ~/.t3 is never touched.

import { spawn } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, writeFileSync, mkdirSync, existsSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { createHmac, randomBytes } from "node:crypto";
import { createServer } from "node:net";
import assert from "node:assert/strict";

const rustDir = join(dirname(fileURLToPath(import.meta.url)), "..");
const repo = join(rustDir, "..");
const flag = (name) => process.argv.includes(name);
const opt = (name, fallback) => {
  const i = process.argv.indexOf(name);
  return i >= 0 ? process.argv[i + 1] : fallback;
};

// ---------- normalisation ----------
const PATTERNS = [
  [/\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})\b/g, "<time>"],
  [/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi, "<uuid>"],
  [/\b[0-9A-HJKMNP-TV-Z]{26}\b/g, "<ulid>"],
  [/127\.0\.0\.1:\d+/g, "127.0.0.1:<port>"],
  [/localhost:\d+/g, "localhost:<port>"],
];

const TIME_KEY = /(At|Ms|Time|Timestamp)$/;

export function normalise(value, ctx, key = "") {
  if (typeof value === "string") {
    let s = value;
    for (const [from, to] of ctx.replacements) s = s.split(from).join(to);
    for (const [re, to] of PATTERNS) s = s.replace(re, to);
    return s;
  }
  if (Array.isArray(value)) return value.map((v) => normalise(v, ctx, key));
  if (value && typeof value === "object") {
    const out = {};
    for (const k of Object.keys(value).sort()) {
      out[k] = ctx.volatileKeys.has(k) ? `<${k}>` : normalise(value[k], ctx, k);
    }
    return out;
  }
  // Epoch millis differ run to run, but only time-named fields are masked.
  if (typeof value === "number" && value > 1_500_000_000_000 && TIME_KEY.test(key)) return "<epoch-ms>";
  return value;
}

// ---------- process helpers ----------
// Same list as rust/desktop/src/backend.rs SCRUBBED_ENV: these override the
// bootstrap and could point a test server at the live ~/.t3 install.
const SCRUBBED_ENV = [
  "T3CODE_PORT", "T3CODE_MODE", "T3CODE_NO_BROWSER", "T3CODE_HOST", "T3CODE_DESKTOP_WS_URL",
  "T3CODE_DESKTOP_LAN_HOST", "T3CODE_DESKTOP_HTTPS_ENDPOINTS", "T3CODE_TAILSCALE_SERVE",
  "T3CODE_TAILSCALE_SERVE_PORT", "T3CODE_HOME", "VITE_DEV_SERVER_URL",
];
function scrubbedEnv() {
  const env = { ...process.env, T3CODE_DEV_ALLOWED_ORIGINS: "rscode://localhost" };
  for (const name of SCRUBBED_ENV) delete env[name];
  return env;
}
const freePort = () =>
  new Promise((resolve, reject) => {
    const srv = createServer();
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
    srv.on("error", reject);
  });

async function waitForPort(port, child, timeoutMs = 60_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) throw new Error(`process exited with ${child.exitCode}`);
    try {
      await fetch(`http://127.0.0.1:${port}/`, { signal: AbortSignal.timeout(500) });
      return;
    } catch {
      await new Promise((r) => setTimeout(r, 100));
    }
  }
  throw new Error(`port ${port} never answered`);
}

// packages/shared/src/desktopBootstrapToken.ts: the app sends a secret and
// derives 12-hour tokens, so parity runs the same path.
const currentToken = (secret) =>
  createHmac("sha256", secret).update(`t3-desktop-bootstrap:${Math.floor(Date.now() / (12 * 60 * 60 * 1000))}`).digest("hex");

async function startNode(home) {
  const port = await freePort();
  const secret = randomBytes(32).toString("hex");
  const token = currentToken(secret);
  const entry = opt("--server-entry", join(repo, "apps/server/dist/bin.mjs"));
  const child = spawn(opt("--node", process.execPath), [entry, "--bootstrap-fd", "3"], {
    stdio: ["ignore", "pipe", "pipe", "pipe"],
    env: scrubbedEnv(),
  });
  const log = [];
  child.stdout.on("data", (d) => log.push(String(d)));
  child.stderr.on("data", (d) => log.push(String(d)));
  child.stdio[3].end(
    JSON.stringify({
      mode: "desktop",
      noBrowser: true,
      port,
      t3Home: home,
      host: "127.0.0.1",
      desktopBootstrapToken: token,
      desktopBootstrapSecret: secret,
      tailscaleServeEnabled: false,
      tailscaleServePort: 443,
      desktopAppUpdate: false,
    }) + "\n",
  );
  try {
    await waitForPort(port, child);
  } catch (e) {
    child.kill("SIGTERM");
    throw new Error(`${e.message}\n${log.join("").slice(-4000)}`);
  }
  return { child, port, token };
}

async function startGateway(upstreamPort) {
  const bin = opt("--gateway", join(rustDir, "target/debug/rscode-gateway"));
  const child = spawn(bin, ["--listen", "127.0.0.1:0", "--upstream", `http://127.0.0.1:${upstreamPort}`], {
    stdio: ["ignore", "pipe", "inherit"],
  });
  const port = await new Promise((resolve, reject) => {
    let buf = "";
    child.stdout.on("data", (d) => {
      buf += d;
      const m = buf.match(/listening on http:\/\/127\.0\.0\.1:(\d+)/);
      if (m) resolve(Number(m[1]));
    });
    child.on("exit", (code) => reject(new Error(`gateway exited with ${code}`)));
  });
  return { child, port };
}

// ---------- RPC session ----------
const ACK_WINDOW = 4; // DEFAULT_SOCKET_ACK_WINDOW in packages/shared/src/socketFrameParts.ts
const FRAME_PART_PREFIX = "\u001e";
const BYTE_WINDOWED = new Set(["terminal.attach", "terminal.observe"]);
async function bearer(httpBase, token) {
  const body = new URLSearchParams({
    grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
    subject_token: token,
    subject_token_type: "urn:t3:params:oauth:token-type:environment-bootstrap",
    requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
    client_label: "rscode parity",
    client_device_type: "desktop",
  });
  const res = await fetch(`${httpBase}/oauth/token`, { method: "POST", body });
  if (!res.ok) throw new Error(`token exchange ${res.status}: ${await res.text()}`);
  return (await res.json()).access_token;
}

async function runScenario(scenario, httpPort, nodeToken) {
  const httpBase = `http://127.0.0.1:${httpPort}`;
  const access = await bearer(httpBase, nodeToken);
  const ticketRes = await fetch(`${httpBase}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { authorization: `Bearer ${access}` },
  });
  if (!ticketRes.ok) throw new Error(`ticket ${ticketRes.status}: ${await ticketRes.text()}`);
  const { ticket } = await ticketRes.json();
  // Connect exactly like packages/client-runtime/src/rpc/session.ts.
  const ws = new WebSocket(
    `ws://127.0.0.1:${httpPort}/ws?wsTicket=${encodeURIComponent(ticket)}&frameParts=1&ackWindow=${ACK_WINDOW}`,
  );
  await new Promise((resolve, reject) => {
    ws.onopen = resolve;
    ws.onerror = () => reject(new Error("websocket failed to open"));
  });
  const frames = [];
  const pending = new Map();
  const ackCounts = new Map();
  let partial = "";
  let done;
  const allDone = new Promise((r) => (done = r));
  ws.onmessage = (event) => {
    // joinSocketFrameParts: parts carry a \u001e prefix until the last one.
    if (event.data.startsWith(FRAME_PART_PREFIX)) {
      partial += event.data.slice(1);
      return;
    }
    const whole = partial + event.data;
    partial = "";
    const parsed = JSON.parse(whole);
    for (const msg of Array.isArray(parsed) ? parsed : [parsed]) {
      frames.push(msg);
      const id = String(msg.requestId);
      if (msg._tag === "Chunk") {
        // The client acks byte-windowed streams 1-for-1 and coalesces the rest per ackWindow.
        const n = (ackCounts.get(id) ?? 0) + 1;
        const byteWindowed = BYTE_WINDOWED.has(pending.get(id));
        if (byteWindowed || n >= ACK_WINDOW) {
          ackCounts.set(id, 0);
          ws.send(JSON.stringify({ _tag: "Ack", requestId: msg.requestId }));
        } else {
          ackCounts.set(id, n);
        }
      }
      if (msg._tag === "Exit") {
        pending.delete(id);
        if (pending.size === 0) done();
      }
    }
  };
  scenario.requests.forEach((req, i) => {
    const id = String(i + 1);
    pending.set(id, req.tag);
    ws.send(JSON.stringify({ _tag: "Request", id, tag: req.tag, payload: req.payload ?? {}, headers: [] }));
  });
  await Promise.race([allDone, new Promise((r) => setTimeout(r, scenario.timeoutMs ?? 5000))]);
  ws.close();
  // A stream that never exits is a failure, not a shorter golden.
  if (pending.size > 0) {
    throw new Error(`no Exit for ${[...pending.entries()].map(([id, tag]) => `${tag} (#${id})`).join(", ")}`);
  }
  return frames.filter((f) => f._tag !== "Pong");
}

async function runAgainst(target, scenario) {
  const home = mkdtempSync(join(tmpdir(), "rscode-parity-"));
  const node = await startNode(home);
  let gateway;
  try {
    let port = node.port;
    if (target === "gateway") {
      gateway = await startGateway(node.port);
      port = gateway.port;
    }
    const frames = await runScenario(scenario, port, node.token);
    const ctx = {
      replacements: [[home, "<home>"], [node.token, "<token>"]],
      volatileKeys: new Set(scenario.volatileKeys ?? []),
    };
    return normalise(frames, ctx);
  } finally {
    gateway?.child.kill("SIGTERM");
    node.child.kill("SIGTERM");
    rmSync(home, { recursive: true, force: true });
  }
}

// ---------- main ----------
function selfTest() {
  const ctx = { replacements: [["/tmp/home-x", "<home>"]], volatileKeys: new Set(["durationMs"]) };
  assert.deepEqual(
    normalise(
      { b: "at 2026-12-07T10:00:00.123Z in /tmp/home-x", a: "id 0f8fad5b-d9cb-469f-a165-70867728950e", durationMs: 12, createdAt: 1765100000000, count: 1765100000000, ok: 3 },
      ctx,
    ),
    { a: "id <uuid>", b: "at <time> in <home>", count: 1765100000000, createdAt: "<epoch-ms>", durationMs: "<durationMs>", ok: 3 },
  );
  assert.equal(normalise("ws://127.0.0.1:51234/ws", ctx), "ws://127.0.0.1:<port>/ws");
  console.log("self-test ok");
}

async function main() {
  if (flag("--self-test")) return selfTest();
  const dir = join(rustDir, "parity/scenarios");
  const goldens = join(rustDir, "parity/goldens");
  mkdirSync(goldens, { recursive: true });
  const only = opt("--only");
  const files = readdirSync(dir).filter((f) => f.endsWith(".json") && (!only || f.startsWith(only)));
  if (files.length === 0) {
    console.error(only ? `no scenario matches --only ${only}` : `no scenarios in ${dir}`);
    process.exit(1);
  }
  let failed = 0;
  for (const file of files) {
    const scenario = JSON.parse(readFileSync(join(dir, file), "utf8"));
    const goldenPath = join(goldens, file);
    const direct = await runAgainst("node", scenario);
    if (flag("--record")) {
      writeFileSync(goldenPath, JSON.stringify(direct, null, 2) + "\n");
      console.log(`recorded ${file} (${direct.length} frames)`);
      continue;
    }
    const viaGateway = await runAgainst("gateway", scenario);
    const problems = [];
    try {
      assert.deepEqual(viaGateway, direct);
    } catch (e) {
      problems.push(`gateway differs from Node:\n${e.message}`);
    }
    if (existsSync(goldenPath)) {
      try {
        assert.deepEqual(direct, JSON.parse(readFileSync(goldenPath, "utf8")));
      } catch (e) {
        problems.push(`Node differs from golden (upstream changed? re-record after review):\n${e.message}`);
      }
    } else {
      problems.push("no golden; run with --record");
    }
    if (problems.length) {
      failed++;
      console.log(`FAIL ${file}\n${problems.join("\n")}`);
    } else {
      console.log(`ok   ${file} (${direct.length} frames)`);
    }
  }
  if (failed) process.exit(1);
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
