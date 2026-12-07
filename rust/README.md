# rscode — T3 Code desktop on Rust + Tauri (macOS)

Plan: [docs/PLAN.md](docs/PLAN.md). Progress: [docs/PARITY.md](docs/PARITY.md). Rules for agents: [AGENTS.md](AGENTS.md).

## One-time setup on the Mac

Quick path: `cd ~/Developer/t3code-rs && rust/tools/mac-setup.sh` checks the tools below, builds everything, runs the tests and records the parity goldens. Manual steps:

```sh
xcode-select --install                       # if not installed
curl https://sh.rustup.rs -sSf | sh          # Rust toolchain
cargo install tauri-cli --version '^2'       # cargo tauri …
# Node >= 24.10 (nvm or Homebrew) and Vite+ (vp), as upstream requires:
# see docs/operations/00_development.md

git clone -b rust-port https://github.com/DraksBG/t3code ~/Developer/t3code-rs
cd ~/Developer/t3code-rs
git remote add upstream https://github.com/pingdotgg/t3code.git
vp i
```

## Build the upstream parts the shell runs

```sh
vp run --filter t3 build:bundle              # apps/server/dist/bin.mjs
vp run --filter @t3tools/web build           # apps/web/dist
```

## Run

```sh
cd rust
cargo run -p rscode-desktop                  # dev build against the checkout
cargo tauri build --config desktop/tauri.release.conf.json   # rust/target/release/bundle/macos/rscode.app
```

The app keeps its data in `~/.rscode`; it never opens `~/.t3/userdata` (your T3 Code install).

The window has system glass behind the page (Liquid Glass on macOS 26, the sidebar material before). rscode publishes [themes/liquid-glass.json](themes/liquid-glass.json) as an environment theme and makes it the default once; any theme picked later in Settings → Appearance sticks, and opaque themes look as in T3 Code.

Overrides: `RSCODE_NODE`, `RSCODE_SERVER_ENTRY`, `RSCODE_WEB_DIST`, `RSCODE_HOME`,
`RSCODE_FORCE_NODE=all|method,…` (send methods back to Node), `RSCODE_LOG=debug`.

## Test

```sh
cd rust && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && cd ..
node rust/desktop/bridge.test.mjs
node rust/tools/parity-inventory.mjs --check && node rust/tools/bridge-spec.mjs --check
node rust/tools/parity-run.mjs --record       # once, from upstream Node
node rust/tools/parity-run.mjs                # gateway must equal Node and the goldens
```

## Benchmark against upstream T3 Code

Quit T3 Code first; the script launches both apps itself. Upstream T3 Code runs on its normal data, as when you open it; rscode runs on a throwaway home.

```sh
rust/bench/run.sh --quick                     # idle, 60 s each
rust/bench/run.sh --quick --copy-state        # rscode gets a copy of your thread database
rust/bench/run.sh --scenario manual --duration 300   # you open Claude threads while it samples
```

Results go to `rust/bench/results/<timestamp>/` (CSV plus a summary table).

## Daily upstream sync

```sh
rust/tools/install-sync-agent.sh              # daily 09:07 via launchd
RSCODE_NO_PUSH=1 RSCODE_SKIP_BENCH=1 rust/tools/sync-upstream.sh   # try it once by hand
```

Optional agents for drafting and reviewing port work, set in your shell profile:

```sh
export RSCODE_PORT_AGENT='claude -p --model claude-opus-5-5'
export RSCODE_REVIEW_AGENT='claude -p --model claude-fable-5-2'
```

These run headless `claude -p`, which counts against your Claude plan's usage.
