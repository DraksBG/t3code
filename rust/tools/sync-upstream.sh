#!/usr/bin/env bash
# Daily upstream sync for the rscode port (run on the Mac by launchd; see
# install-sync-agent.sh). Works in its own git worktree, so your checkout is
# never switched or touched. Merges pingdotgg/t3code, regenerates the parity
# files, tests, and only then pushes. Port work is drafted on a separate
# branch for review; nothing ported is merged automatically.
#
# Env:
#   RSCODE_REPO           your checkout (default: ~/Developer/t3code-rs)
#   RSCODE_SYNC_WORKTREE  worktree used by the sync (default: next to the checkout)
#   RSCODE_PORT_AGENT     command that drafts ports, prompt on stdin (empty = skip)
#                         e.g. 'claude -p --model claude-opus-5-5'
#   RSCODE_REVIEW_AGENT   command that reviews the drafted branch (empty = skip)
#                         e.g. 'claude -p --model claude-fable-5-2'
#   RSCODE_BENCH=1        also build and run the memory benchmark (off by default:
#                         it launches the T3 Code app)
#   RSCODE_NO_PUSH=1      do everything locally, push nothing
set -euo pipefail

REPO="${RSCODE_REPO:-$HOME/Developer/t3code-rs}"
WT="${RSCODE_SYNC_WORKTREE:-$(dirname "$REPO")/.t3code-rs-sync}"
LOG_DIR="${RSCODE_HOME:-$HOME/.rscode}/sync"
mkdir -p "$LOG_DIR"
STAMP="$(date +%Y-%m-%d)"
REPORT="$LOG_DIR/$STAMP.md"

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

# One run at a time (launchd plus a manual kickstart would share a worktree).
LOCK_DIR="$LOG_DIR/.running"
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
  if kill -0 "$(cat "$LOCK_DIR/pid" 2>/dev/null)" 2>/dev/null; then
    echo "another sync is running (PID $(cat "$LOCK_DIR/pid"))"
    exit 0
  fi
  rm -rf "$LOCK_DIR" && mkdir "$LOCK_DIR"
fi
echo $$ >"$LOCK_DIR/pid"
trap 'rm -rf "$LOCK_DIR"' EXIT

git -C "$REPO" remote get-url upstream >/dev/null 2>&1 || git -C "$REPO" remote add upstream https://github.com/pingdotgg/t3code.git
git -C "$REPO" fetch -q upstream main
git -C "$REPO" fetch -q origin
NEW="$(git -C "$REPO" rev-parse upstream/main)"
# The last merged upstream commit is whatever origin/rust-port records, so a
# failed run is simply retried tomorrow.
OLD="$(git -C "$REPO" show origin/rust-port:rust/parity/upstream.lock 2>/dev/null || git -C "$REPO" merge-base origin/rust-port upstream/main)"
if [ "$OLD" = "$NEW" ]; then
  notify "Already up to date with upstream ${NEW:0:10}"
  exit 0
fi

[ -d "$WT" ] || git -C "$REPO" worktree add -q --detach "$WT" origin/rust-port
# reset/clean below must only ever run in the sync's own worktree.
COMMON="$(cd "$REPO" && cd "$(git rev-parse --git-common-dir)" && pwd)"
[ "$(cd "$WT" && cd "$(git rev-parse --git-common-dir 2>/dev/null)" 2>/dev/null && pwd)" = "$COMMON" ] \
  || fail "$WT is not a worktree of $REPO; refusing to reset it"
[ "$(cd "$WT" && git rev-parse --show-toplevel)" != "$(cd "$REPO" && git rev-parse --show-toplevel)" ] \
  || fail "the sync worktree must not be your checkout"
cd "$WT"
git checkout -q --detach origin/rust-port
git reset -q --hard origin/rust-port
git clean -fdq

node rust/tools/classify-upstream.mjs "$OLD" "$NEW" >"$REPORT"
node rust/tools/classify-upstream.mjs "$OLD" "$NEW" --json >"$LOG_DIR/$STAMP.json"
grep -q "^## Warning: upstream touched rust/" "$REPORT" && fail "upstream changed files under rust/; merge by hand"

git merge -q --no-edit -m "chore(rust): merge upstream ${NEW:0:10}" "$NEW" || {
  git merge --abort
  fail "merge conflict (the fork must not edit upstream files)"
}
node rust/tools/bridge-spec.mjs >/dev/null
node rust/tools/parity-inventory.mjs >/dev/null || fail "parity inventory rejected status.json after the merge"
{ (cd rust && cargo test --workspace --quiet) && node rust/desktop/bridge.test.mjs; } >"$LOG_DIR/$STAMP.test.log" 2>&1 || fail "tests failed after merge"

# Record the merged commit only now that everything passed.
echo "$NEW" >rust/parity/upstream.lock
git add rust/docs/PARITY.md rust/desktop/bridge-spec.json rust/parity/upstream.lock
git commit -q -m "chore(rust): regenerate parity files for upstream ${NEW:0:10}"
push HEAD:refs/heads/rust-port
MERGED="$(git rev-parse HEAD)"
# main mirrors upstream: fast-forward only, so fork commits there are never lost.
push "$NEW:refs/heads/main" || notify "main is not a fast-forward of upstream; left as is"

if [ -n "${RSCODE_PORT_AGENT:-}" ] && node -e "process.exit(require('$LOG_DIR/$STAMP.json').needsPortWork ? 0 : 1)"; then
  # One branch per upstream commit; an existing one may hold review fixes, so it is never reset.
  BRANCH="port/${NEW:0:10}"
  if git -C "$REPO" rev-parse -q --verify "origin/$BRANCH" >/dev/null; then
    notify "Upstream ${NEW:0:10} merged. $BRANCH already exists; not redrafting"
    exit 0
  fi
  git checkout -q -b "$BRANCH" "$MERGED"
  {
    echo "Follow rust/AGENTS.md exactly. Port these upstream changes to the Rust/Tauri code under rust/ on branch $BRANCH."
    echo "Do not edit files outside rust/. Run cargo test and clippy. Commit when green. Do not merge."
    echo
    cat "$REPORT"
  } | eval "$RSCODE_PORT_AGENT" >"$LOG_DIR/$STAMP.port.log" 2>&1 || notify "Port agent exited with an error; see $STAMP.port.log"
  if [ -z "$(git rev-list "$MERGED..$BRANCH")" ]; then
    notify "Upstream ${NEW:0:10} merged. Port work is needed but the agent made no commits; see $STAMP.md"
  else
    if [ -n "${RSCODE_REVIEW_AGENT:-}" ]; then
      {
        echo "You are an independent reviewer. You have not seen this work before."
        echo "Review the diff $MERGED..$BRANCH against rust/AGENTS.md and the upstream changes below."
        echo "Report regressions, behaviour that differs from upstream, missing tests. Do not edit files."
        echo
        cat "$REPORT"
        git diff "$MERGED..$BRANCH"
      } | eval "$RSCODE_REVIEW_AGENT" >"$LOG_DIR/$STAMP.review.md" 2>&1 || true
    fi
    push "$BRANCH"
    notify "Upstream ${NEW:0:10} merged. Port draft on $BRANCH; review in $STAMP.review.md"
  fi
  git checkout -q --detach "$MERGED"
elif node -e "process.exit(require('$LOG_DIR/$STAMP.json').needsPortWork ? 0 : 1)"; then
  notify "Upstream ${NEW:0:10} merged. Port work needed; see $STAMP.md"
else
  notify "Upstream ${NEW:0:10} merged. No port work needed."
fi

if [ "${RSCODE_BENCH:-}" = 1 ]; then
  rust/bench/run.sh --quick --build >"$LOG_DIR/$STAMP.bench.log" 2>&1 || notify "Benchmark failed; see $STAMP.bench.log"
fi
