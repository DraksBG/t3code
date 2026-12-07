#!/usr/bin/env bash
# Memory benchmark: upstream T3 Code (Electron) vs rscode (Tauri), macOS only.
#
#   rust/bench/run.sh --quick
#   rust/bench/run.sh --scenario idle --duration 120
#   rust/bench/run.sh --scenario manual --duration 300   # you drive the app while it samples
#   rust/bench/run.sh --only rscode
#   rust/bench/run.sh --build --quick              # rebuild rscode.app first
#
# Memory is "Physical footprint" (what Activity Monitor shows) from vmmap,
# summed over the app's whole process tree. rscode's WebKit content processes
# are XPC services parented to launchd, so WebKit processes that appear after
# rscode starts are counted for rscode (re-scanned every sample); keep Safari
# and other WebKit apps idle while it runs. Electron's helpers are children.
#
# Upstream T3 Code runs exactly as when you open it (its own profile and data;
# Electron's profile folder cannot be redirected), so only run this yourself,
# never unattended. rscode runs on a throwaway home; --copy-state seeds it with
# a copy of your T3 Code thread database for a like-for-like comparison.
# A sample that cannot be read, or a startup that never finishes, aborts.
#
# Regression gate: rscode's mean is compared with a pinned baseline per
# scenario (results/baseline-<scenario>.mean, set by the first run or
# --set-baseline) and fails above +5%.
#
# Env / flags:
#   --electron PATH   upstream app bundle (default: newest /Applications/T3 Code*.app)
#   --rscode PATH     rscode app bundle (default: rust/target/release/bundle/macos/rscode.app)
#   --interval SECS   sampling interval (default 5)
#   --settle SECS     wait after launch before sampling (default 20)
set -euo pipefail
[ "$(uname)" = Darwin ] || { echo "macOS only" >&2; exit 2; }

HERE="$(cd "$(dirname "$0")" && pwd)"
SCENARIO=idle DURATION=60 INTERVAL=5 SETTLE=20 ONLY="" BUILD="" COPY_STATE="" SET_BASELINE=""
ELECTRON="" RSCODE="$HERE/../target/release/bundle/macos/rscode.app"
while [ $# -gt 0 ]; do
  case "$1" in
    --quick) SCENARIO=idle DURATION=60 ;;
    --scenario) SCENARIO="$2"; shift ;;
    --duration) DURATION="$2"; shift ;;
    --interval) INTERVAL="$2"; shift ;;
    --settle) SETTLE="$2"; shift ;;
    --electron) ELECTRON="$2"; shift ;;
    --rscode) RSCODE="$2"; shift ;;
    --only) ONLY="$2"; shift ;;
    --build) BUILD=1 ;;
    --copy-state) COPY_STATE=1 ;;
    --set-baseline) SET_BASELINE=1 ;;
    *) echo "unknown flag $1" >&2; exit 2 ;;
  esac
  shift
done
if [ -z "$ELECTRON" ]; then
  ELECTRON="$(ls -dt /Applications/T3\ Code*.app 2>/dev/null | head -1 || true)"
fi

OUT="$HERE/results/$(date +%Y%m%d-%H%M%S)-$SCENARIO"
mkdir -p "$OUT"
CSV="$OUT/samples.csv"
echo "app,scenario,elapsed_s,footprint_mb,processes" >"$CSV"

footprint_mb() { # pid -> MB (0 if gone)
  vmmap --summary "$1" 2>/dev/null | awk '/^Physical footprint:/ {
    v=$3; u=substr(v,length(v)); n=substr(v,1,length(v)-1)+0
    if (u=="K") n/=1024; else if (u=="G") n*=1024; else if (u!="M") n=v/1048576
    printf "%.1f", n; found=1 } END { if (!found) print 0 }'
}

descendants() { # root pid -> root + all descendants
  ps -axo pid=,ppid= | awk -v root="$1" '
    { parent[$1]=$2; pids[NR]=$1 }
    END { keep[root]=1; changed=1
      # Test membership with "in": reading keep[x] would create the key.
      while (changed) { changed=0
        for (i in pids) { p=pids[i]; if (!(p in keep) && (parent[p] in keep)) { keep[p]=1; changed=1 } } }
      for (p in keep) print p }'
}

webkit_pids() { pgrep -f 'com\.apple\.WebKit\.(WebContent|Networking|GPU)' 2>/dev/null | sort -n || true; }

sample_app() { # name executable
  local name="$1" exe="$2"
  if pgrep -f "$exe" >/dev/null 2>&1; then
    echo "$name is already running; quit it first so the benchmark owns the process" >&2
    return 1
  fi
  local home=""
  local before_webkit; before_webkit="$(webkit_pids)"
  local t0; t0=$(date +%s)
  if [ "$name" = rscode ]; then
    home="$(mktemp -d /tmp/rscode-bench-home.XXXXXX)"
    if [ -n "$COPY_STATE" ] && [ -f "$HOME/.t3/userdata/statev2.sqlite" ]; then
      mkdir -p "$home/userdata"
      # A read-only copy; T3 Code is not running, so the file is consistent.
      cp "$HOME/.t3/userdata/statev2.sqlite" "$home/userdata/statev2.sqlite"
    fi
    env -u T3CODE_HOME RSCODE_HOME="$home" "$exe" >"$OUT/$name.log" 2>&1 &
  else
    "$exe" >"$OUT/$name.log" 2>&1 &
  fi
  local root=$!
  # Startup proxy: seconds until the tree has a listening TCP socket (backend up).
  local startup="timeout"
  for _ in $(seq 1 600); do
    local pids; pids="$(descendants "$root" | paste -sd, -)"
    if lsof -nP -a -p "$pids" -iTCP -sTCP:LISTEN >/dev/null 2>&1; then
      startup=$(( $(date +%s) - t0 )); break
    fi
    sleep 0.1
  done
  if [ "$startup" = timeout ]; then
    kill -TERM "$root" 2>/dev/null || true
    wait "$root" 2>/dev/null || true
    echo "$name never started its server (60 s); see $OUT/$name.log" | tee -a "$OUT/summary.txt" >&2
    return 1
  fi
  echo "$name: backend listening after ${startup}s" | tee -a "$OUT/summary.txt"
  if [ "$SCENARIO" = manual ]; then
    osascript -e "display notification \"Use $name now: open your usual Claude threads. Sampling for ${DURATION}s.\" with title \"rscode benchmark\"" >/dev/null 2>&1 || true
  fi
  sleep "$SETTLE"
  local start; start=$(date +%s)
  local failed=""
  while [ $(( $(date +%s) - start )) -lt "$DURATION" ]; do
    local total=0 count=0 webkit=""
    # Electron's renderer and GPU helpers are its children; only WKWebView needs this.
    [ "$name" = rscode ] && webkit="$(comm -13 <(echo "$before_webkit") <(webkit_pids))"
    local root_mb; root_mb="$(footprint_mb "$root")"
    if [ "$root_mb" = 0 ]; then
      failed="could not read the footprint of $name (PID $root): app exited or vmmap was refused"
      break
    fi
    for pid in $(descendants "$root") $webkit; do
      local mb; mb="$(footprint_mb "$pid")"
      total=$(awk -v a="$total" -v b="$mb" 'BEGIN { printf "%.1f", a+b }')
      count=$((count + 1))
    done
    echo "$name,$SCENARIO,$(( $(date +%s) - start )),$total,$count" >>"$CSV"
    sleep "$INTERVAL"
  done
  # Stop only the PID we started; its children exit with it.
  kill -TERM "$root" 2>/dev/null || true
  wait "$root" 2>/dev/null || true
  # Give the app's server a moment to exit before its home disappears.
  sleep 2
  [ -n "$home" ] && rm -rf "$home"
  if [ -n "$failed" ]; then
    echo "$failed" | tee -a "$OUT/summary.txt" >&2
    return 1
  fi
}

executable_of() { # app bundle -> main executable
  local name; name="$(defaults read "$1/Contents/Info" CFBundleExecutable 2>/dev/null)"
  echo "$1/Contents/MacOS/$name"
}

if [ -n "$BUILD" ]; then
  (cd "$HERE/../desktop" && cargo tauri build --config tauri.release.conf.json) >"$OUT/build.log" 2>&1 \
    || { echo "rscode build failed; see $OUT/build.log" >&2; exit 1; }
fi
if [ "$ONLY" != rscode ]; then
  [ -n "$ELECTRON" ] && [ -d "$ELECTRON" ] || { echo "upstream app not found; pass --electron" >&2; exit 1; }
  sample_app electron "$(executable_of "$ELECTRON")"
fi
if [ "$ONLY" != electron ]; then
  [ -d "$RSCODE" ] || { echo "rscode app not found at $RSCODE; build with --build or cargo tauri build" >&2; exit 1; }
  sample_app rscode "$(executable_of "$RSCODE")"
fi

awk -F, 'NR > 1 { n[$1]++; s[$1]+=$4; if ($4 > m[$1]) m[$1]=$4; v[$1, n[$1]]=$4 }
  END {
    print "\n| App | Samples | Mean MB | Peak MB |"; print "| --- | ---: | ---: | ---: |"
    for (a in n) printf "| %s | %d | %.0f | %.0f |\n", a, n[a], s[a]/n[a], m[a]
  }' "$CSV" | tee -a "$OUT/summary.txt"
# Regression gate against the pinned baseline (not the previous run, which
# would let small regressions accumulate).
NOW_MEAN="$(awk -F, 'NR > 1 && $1 == "rscode" { s += $4; n++ } END { if (n) printf "%.1f", s / n }' "$CSV")"
BASELINE="$HERE/results/baseline-$SCENARIO$([ -n "$COPY_STATE" ] && echo -copied).mean"
if [ -n "$NOW_MEAN" ]; then
  if [ -n "$SET_BASELINE" ] || [ ! -f "$BASELINE" ]; then
    echo "$NOW_MEAN" >"$BASELINE"
    echo "baseline for $SCENARIO set to ${NOW_MEAN} MB" | tee -a "$OUT/summary.txt"
  elif awk -v a="$NOW_MEAN" -v b="$(cat "$BASELINE")" 'BEGIN { exit !(a > b * 1.05) }'; then
    echo "REGRESSION: rscode mean ${NOW_MEAN} MB vs baseline $(cat "$BASELINE") MB (> 5%)" | tee -a "$OUT/summary.txt"
    echo "results: $OUT"
    exit 3
  else
    echo "rscode mean ${NOW_MEAN} MB vs baseline $(cat "$BASELINE") MB: within 5%" | tee -a "$OUT/summary.txt"
  fi
fi
echo "results: $OUT"
