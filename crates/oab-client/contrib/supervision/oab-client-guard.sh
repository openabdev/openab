#!/usr/bin/env bash
set -euo pipefail

# Layer 2 runtime-managed cron / backstop guard for oab-client.
# Safe to run periodically (e.g. every 1-5 minutes):
# - Respects daemon.lock and waiter.lock (never spawns duplicates).
# - Uses `oab-client hook-check` to relaunch the daemon directly when unhealthy (no daemon supervisor).

STATE_DIR="${STATE_DIR:-${OAB_CLIENT_STATE_DIR:-$HOME/.local/state/oab-client}}"
OAB_CLIENT_BIN="${OAB_CLIENT_BIN:-oab-client}"
LOG_DIR="${LOG_DIR:-$STATE_DIR/logs}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

mkdir -p "$STATE_DIR" "$LOG_DIR"
chmod 700 "$STATE_DIR"

# Ensure daemon is healthy (hook-check relaunches `oab-client daemon` directly if needed).
"$OAB_CLIENT_BIN" hook-check --state-dir "$STATE_DIR" >/dev/null || true

status_json=$("$OAB_CLIENT_BIN" status --state-dir "$STATE_DIR")
waiter_alive=$(printf '%s' "$status_json" | python3 -c 'import json,sys; print("1" if json.load(sys.stdin)["waiter_alive"] else "0")')

if [ "$waiter_alive" = "0" ]; then
  if command -v systemctl >/dev/null 2>&1 && systemctl --user is-enabled oab-client-waiter.service >/dev/null 2>&1; then
    systemctl --user start oab-client-waiter.service
  else
    nohup "$SCRIPT_DIR/oab-client-supervise-waiter.sh" >>"$LOG_DIR/waiter.log" 2>&1 </dev/null &
  fi
fi
