#!/usr/bin/env bash
# Daily upstream sync for the rscode port (run on the Mac by launchd; see
# install-sync-agent.sh). Merges pingdotgg/t3code into the fork, regenerates
# the parity files, reports what the port must follow, drafts port work on a
# separate branch for review, and benchmarks. It never merges port work itself.
#
# Env:
#   RSCODE_REPO          checkout to sync (default: ~/Developer/t3code-rs)
#   RSCODE_PORT_AGENT    command that drafts ports, prompt on stdin (empty = skip)
#                        e.g. 'claude -p --model claude-opus-5-5'
#   RSCODE_REVIEW_AGENT  command that reviews the drafted branch (empty = skip)
#                        e.g. 'claude -p --model claude-fable-5-2'
#   RSCODE_SKIP_BENCH=1  skip the build + memory benchmark
#   RSCODE_NO_PUSH=1     do everything locally, push nothing
set -euo pipefail

REPO="${RSCODE_REPO:-$HOME/Developer/t3code-rs}"
LOG_DIR="${RSCODE_HOME:-$HOME/.rscode}/sync"
mkdir -p "$LOG_DIR"
STAMP="$(date +%Y-%m-%d)"
REPORT="$LOG_DIR/$STAMP.md"
cd "$REPO"

notify() {
  osascript -e "display notification \"$1\" with title \"rscode upstream sync\"" >/dev/null 2>&1 || true
  echo "$1"
}
fail() {
  notify "Sync stopped: $1 (log: $LOG_DIR)"
  exit 1
}
push() {
  [ "${RSCODE_NO_PUSH:-}" = 1 ] || git -c push.negotiate=true push -q origin "$@"
}

[ -z "$(git status --porcelain)" ] || fail "working tree is not clean"
git remote get-url upstream >/dev/null 2>&1 || git remote add upstream https://github.com/pingdotgg/t3code.git

LOCK=rust/parity/upstream.lock
git fetch -q upstream main
git fetch -q origin
NEW="$(git rev-parse upstream/main)"
git checkout -q rust-port
git merge -q --ff-only origin/rust-port 2>/dev/null || true
OLD="$(cat "$LOCK" 2>/dev/null || git merge-base HEAD upstream/main)"
if [ "$OLD" = "$NEW" ]; then
  notify "Already up to date with upstream ${NEW:0:10}"
  exit 0
fi

# main mirrors upstream exactly; the fork's own work lives only on rust-port.
git checkout -q -B main upstream/main
push main --force-with-lease
git checkout -q rust-port

node rust/tools/classify-upstream.mjs "$OLD" "$NEW" >"$REPORT"
node rust/tools/classify-upstream.mjs "$OLD" "$NEW" --json >"$LOG_DIR/$STAMP.json"
if grep -q "^## Warning: upstream touched rust/" "$REPORT"; then
  fail "upstream changed files under rust/; merge by hand"
fi

git merge -q --no-edit -m "chore(rust): merge upstream ${NEW:0:10}" main || {
  git merge --abort
  fail "merge conflict (the fork must not edit upstream files)"
}
node rust/tools/parity-inventory.mjs >/dev/null
node rust/tools/bridge-spec.mjs >/dev/null
echo "$NEW" >"$LOCK"
git add rust/docs/PARITY.md rust/desktop/bridge-spec.json "$LOCK"
git commit -q -m "chore(rust): regenerate parity files for upstream ${NEW:0:10}" || true

(cd rust && cargo test --workspace --quiet) >"$LOG_DIR/$STAMP.test.log" 2>&1 || fail "cargo test failed after merge"
push rust-port

if [ -n "${RSCODE_PORT_AGENT:-}" ] && node -e "process.exit(require('$LOG_DIR/$STAMP.json').needsPortWork ? 0 : 1)"; then
  BRANCH="port/$STAMP"
  git checkout -q -B "$BRANCH" rust-port
  {
    echo "Follow rust/AGENTS.md exactly. Port these upstream changes to the Rust/Tauri code under rust/ on branch $BRANCH."
    echo "Do not edit files outside rust/. Run cargo test and clippy. Commit when green. Do not merge."
    echo
    cat "$REPORT"
  } | eval "$RSCODE_PORT_AGENT" >"$LOG_DIR/$STAMP.port.log" 2>&1 || notify "Port agent failed; see $STAMP.port.log"
  if [ -n "${RSCODE_REVIEW_AGENT:-}" ]; then
    {
      echo "You are an independent reviewer. You have not seen this work before."
      echo "Review the diff rust-port..$BRANCH against rust/AGENTS.md and the upstream changes below."
      echo "Report regressions, behaviour that differs from upstream, missing tests. Do not edit files."
      echo
      cat "$REPORT"
      git diff "rust-port..$BRANCH"
    } | eval "$RSCODE_REVIEW_AGENT" >"$LOG_DIR/$STAMP.review.md" 2>&1 || true
  fi
  push "$BRANCH" --force-with-lease
  git checkout -q rust-port
  notify "Upstream ${NEW:0:10} merged. Port draft on $BRANCH, review in $STAMP.review.md"
else
  notify "Upstream ${NEW:0:10} merged. No port work needed."
fi

if [ "${RSCODE_SKIP_BENCH:-}" != 1 ]; then
  rust/bench/run.sh --quick >"$LOG_DIR/$STAMP.bench.log" 2>&1 || notify "Benchmark failed; see $STAMP.bench.log"
fi
