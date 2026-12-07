# rust/ — fork-owned Rust + Tauri port

Everything in this folder belongs to the DraksBG fork. Read [docs/PLAN.md](docs/PLAN.md) first. The repository root `AGENTS.md` still applies to upstream code.

## Hard rules

1. **Never edit upstream files.** Only `rust/` changes on the `rust-port` branch. If the port seems to need an upstream change, stop and ask the developer.
2. **Never open `~/.t3/userdata`.** That is the developer's live T3 Code install. Rust code and tests use `~/.rscode` or a temp dir.
3. **Never flip a method to native without its parity test.** Add the golden under `rust/parity/goldens/`, make it pass, then set its status in `rust/parity/status.json` and list its upstream sources in `rust/parity/ported-sources.json`.
4. **Port the behaviour, not the structure.** Match wire output, ordering, error tags and side effects exactly; write idiomatic Rust inside.
5. **macOS only.** Windows, Linux and WSL branches in upstream code become `na-macos`, never half-ported code.

## Layout

- `crates/gateway` — HTTP/WebSocket front door; routes RPC methods to Rust or forwards to the Node server.
- `crates/wire` — Effect RPC JSON message types shared by gateway and native handlers.
- `desktop/` — Tauri v2 app (shell, bridge shim, sidecar supervision).
- `parity/` — status, source map, goldens.
- `tools/` — inventory, upstream sync, port drafting.
- `bench/` — macOS memory and startup benchmark.

## Verifying

- `cargo test --workspace` (from `rust/`), `cargo clippy --workspace --all-targets -- -D warnings`, and `node rust/desktop/bridge.test.mjs`.
- `node rust/tools/parity-inventory.mjs --check` after any status change.
- Port branches also run `node rust/tools/parity-run.mjs` and `rust/bench/run.sh`.

## Porting a method

1. Read the upstream handler and its tests. Note every side effect (DB writes, events, files, processes).
2. Record goldens from the Node server with the `Replay` provider.
3. Implement in Rust behind the gateway's native set; port the upstream test cases.
4. Run parity, tests, clippy; update status and source map; regenerate PARITY.md.
5. Request independent review before merge.
