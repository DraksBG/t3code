#!/usr/bin/env bash
# One-shot setup on the Mac: checks tools, builds the upstream server and web
# UI the shell runs, builds and tests rscode, records parity goldens.
#   cd ~/Developer/t3code-rs && rust/tools/mac-setup.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
[ "$(uname)" = Darwin ] || { echo "run this on the Mac" >&2; exit 2; }

step() { printf '\n\033[1m== %s\033[0m\n' "$1"; }
# A tool installed after this Terminal window opened is only on PATH via the
# shell config, so ask an interactive login zsh and adopt its directory.
adopt() {
  command -v "$1" >/dev/null 2>&1 && return 0
  local found
  found="$(zsh -ilc "command -v $1" 2>/dev/null | grep '^/' | tail -1 || true)"
  [ -n "$found" ] && [ -x "$found" ] && export PATH="$(dirname "$found"):$PATH"
  command -v "$1" >/dev/null 2>&1
}
need() { adopt "$1" || { echo "missing: $1 — $2" >&2; exit 1; }; }

step "Checking tools"
xcode-select -p >/dev/null 2>&1 || { echo "missing Xcode Command Line Tools — run: xcode-select --install" >&2; exit 1; }
need cargo "install Rust: curl https://sh.rustup.rs -sSf | sh"
need vp "install Vite+ first: curl -fsSL https://vite.plus | bash"
need node "install Node >= 22.16 (nvm install 24) or let vp provide it"
node -e 'const [a,b]=process.versions.node.split(".").map(Number); process.exit(a>24||(a===24&&b>=10)||(a===22&&b>=16)||(a===23&&b>=11)?0:1)' \
  || { echo "node $(node -v) is too old; the server needs ^22.16 || ^23.11 || >=24.10" >&2; exit 1; }
cargo tauri --version >/dev/null 2>&1 || { step "Installing tauri-cli"; cargo install tauri-cli --version '^2' --locked; }
echo "cargo $(cargo --version | cut -d' ' -f2), node $(node -v), $(cargo tauri --version)"

step "Installing upstream dependencies (vp i)"
vp i

step "Building upstream server (apps/server/dist/bin.mjs)"
vp run --filter t3 build:bundle
step "Building upstream web UI (apps/web/dist)"
vp run --filter @t3tools/web build

step "Rust tests"
(cd rust && cargo test --workspace --quiet)
node rust/desktop/bridge.test.mjs

step "Building rscode.app"
(cd rust/desktop && cargo tauri build --config tauri.release.conf.json)

step "Parity goldens (Node) and check (gateway)"
(cd rust && cargo build -p gateway --quiet)
node rust/tools/parity-run.mjs --record
node rust/tools/parity-run.mjs

APP="rust/target/release/bundle/macos/rscode.app"
step "Done"
echo "App:        open $APP"
echo "Dev run:    (cd rust && cargo run -p rscode-desktop)"
echo "Benchmark:  quit T3 Code, then rust/bench/run.sh --quick"
echo "Daily sync: rust/tools/install-sync-agent.sh"
