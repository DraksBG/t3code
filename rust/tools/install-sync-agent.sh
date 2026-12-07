#!/usr/bin/env bash
# Installs the daily upstream sync as a macOS LaunchAgent (runs while logged in).
# It runs through an interactive login zsh so ~/.zshrc (nvm, PATH, RSCODE_* exports) applies.
#   rust/tools/install-sync-agent.sh            install / update (daily 09:07)
#   rust/tools/install-sync-agent.sh --remove   uninstall
set -euo pipefail

LABEL=dev.draksbg.rscode.sync
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
REPO="$(cd "$(dirname "$0")/../.." && pwd)"
LOG="${RSCODE_HOME:-$HOME/.rscode}/sync/launchd.log"

launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
if [ "${1:-}" = "--remove" ]; then
  rm -f "$PLIST"
  echo "removed $LABEL"
  exit 0
fi

mkdir -p "$(dirname "$PLIST")" "$(dirname "$LOG")"
cat >"$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>/bin/zsh</string><string>-ilc</string>
    <string>RSCODE_REPO='$REPO' '$REPO/rust/tools/sync-upstream.sh'</string>
  </array>
  <key>StartCalendarInterval</key><dict><key>Hour</key><integer>9</integer><key>Minute</key><integer>7</integer></dict>
  <key>StandardOutPath</key><string>$LOG</string>
  <key>StandardErrorPath</key><string>$LOG</string>
</dict>
</plist>
EOF
launchctl bootstrap "gui/$(id -u)" "$PLIST"
echo "installed $LABEL: daily at 09:07, repo $REPO, log $LOG"
echo "run now: launchctl kickstart -k gui/$(id -u)/$LABEL"
