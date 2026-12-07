# Rust + Tauri port of the T3 Code desktop app (macOS)

Goal: the same app, behaviour for behaviour, as upstream T3 Code desktop on macOS, with a Rust backend and a Tauri shell, using less memory and starting faster. Web-hosted, mobile, Windows, Linux and WSL are out of scope.

Working name: **rscode**. The MIT licence covers upstream code, not the T3 Code name or logo ([TRADEMARK.md](../../TRADEMARK.md)), so the app must ship under its own name.

## Architecture

```
┌──────────────────────── rscode.app (Tauri v2) ─────────────────────────┐
│ WKWebView: upstream apps/web build, unchanged                          │
│   window.desktopBridge ← rust/desktop/bridge.js → Tauri commands (Rust) │
│                                                                         │
│ Rust gateway (in-process, crates/gateway)                               │
│   HTTP + /ws ── method in native set? ── yes ─▶ Rust handler            │
│                                     └── no ──▶ Node server (sidecar)    │
└─────────────────────────────────────────────────────────────────────────┘
```

- **UI stays upstream React.** A Tauri app is a Rust core plus a web view. Rewriting 400k lines of React in a Rust UI toolkit would break 1:1 behaviour and make upstream merges impossible.
- **The gateway is the strangler.** The web client speaks Effect RPC as JSON over one WebSocket. The gateway reads each request's `tag` (the method name). Ported methods run in Rust; every other frame is forwarded unchanged to the upstream Node server. Unported features therefore behave exactly like upstream.
- **The Node server shrinks to zero.** Each method moves from Node to Rust only after its parity test passes. The full memory win arrives when no method is left on Node and the sidecar is dropped.
- **Fork-owned code lives only in `rust/`.** Upstream files are never edited, so daily upstream merges cannot conflict.

## Phases and exit gates

| Phase | Scope | Exit gate |
| --- | --- | --- |
| 0. Foundations | Fork, gateway with full pass-through, parity inventory, update channel, memory benchmark | Gateway pass-through tests green; inventory generated; benchmark runs against upstream Electron app |
| 1. Tauri shell | Tauri app loads upstream web build, starts Node server sidecar behind the gateway, implements all 67 macOS bridge members in Rust | Bridge contract test: every non-deferred member implemented; upstream UI scenarios pass in the Tauri build; memory ≤ Electron build on every benchmark scenario |
| 2. Rust core (Claude first) | Persistence on the same `statev2.sqlite` schema, orchestration v2, Claude Code provider, threads, git/worktrees, terminal, checkpoints | Each flipped method passes golden parity tests; upstream unit tests for the module ported; no benchmark regression |
| 3. Rest of the server | Codex (app-server), other providers, pull requests, issues, workflows, scheduled tasks, MCP gateway, previews | Same per-method gate; Node sidecar removable |
| 4. Remote | SSH environments, Tailscale serve, LAN exposure (15 deferred bridge members) | Same gates |

Phase 1 alone removes Chromium and the Electron main process. Phases 2–3 remove the Node server.

## How regressions are prevented

1. **Proxy first.** Anything not ported runs on upstream Node code, so it cannot regress.
2. **Golden parity tests.** Scripted sessions run against the Node server with the deterministic `Replay` provider and fake Anthropic API. The recorded frames become goldens. The same script runs against the gateway with the method set to native; normalised frames must match exactly. A method cannot move to native without one.
3. **Ported unit tests.** Each Rust module carries the cases of the upstream tests it replaces.
4. **UI acceptance.** Upstream web scenarios run against the Tauri build.
5. **Instant fallback.** `RSCODE_FORCE_NODE=method1,method2` (or `all`) routes methods back to Node without a rebuild.
6. **Independent review.** Every port branch is reviewed by a separate reviewer model (Fable 5.2) that has not seen the implementation, plus parity CI.
7. **Benchmarks on every merge.** Memory and startup time per scenario; a regression over 5% fails the merge.

## Data safety

The Rust build uses its own home (`~/.rscode`) and never opens `~/.t3/userdata`, which is the live upstream install. A one-way import copies `statev2.sqlite` when asked.

## Update channel

Daily on the Mac (`rust/tools/sync-upstream.sh`, launchd):

1. Fetch `pingdotgg/t3code`, merge into `main`, then into `rust-port`. Upstream files merge cleanly because the fork never edits them.
2. Regenerate the parity inventory. New RPC methods and bridge members appear as rows: methods default to Node via gateway, bridge members to TODO.
3. Map changed upstream files to Rust modules already ported (`rust/parity/ported-sources.json`). Each hit becomes a port task.
4. For port tasks, draft a branch `port/<date>` with an agent, run tests and parity, request review. Nothing ported is merged without review.
5. Rebuild and run the benchmark; write the report to `rust/bench/results/`.

## Claude specifics

- Upstream drives Claude through the TypeScript Agent SDK, which runs the official `claude` CLI. The Rust provider talks to the same CLI over its streaming JSON protocol and never reads or reuses the login token.
- Usage counts against the user's Claude plan limits, the same as upstream T3 Code.

## Open decisions

- Final product name and bundle id.
- Whether remote access (phase 4) is needed at all.
