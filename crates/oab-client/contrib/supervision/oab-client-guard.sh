#!/usr/bin/env bash
set -euo pipefail

# Layer 2 runtime-managed cron / backstop guard for oab-client.
# Safe to run periodically (e.g. every 1-5 minutes):
# - Respects daemon.lock and waiter.lock (never spawns duplicates).
# - Uses `oab-client hook-check` to relaunch the daemon directly when unhealthy (no daemon supervisor).
# - Preserves `oab-client hook-check` JSON stdout for caller/cron logs.
# - Supports TICK_CADENCE_SECS env var or `--tick-cadence-secs <N>` / `--tick-cadence-secs=<N>`.

STATE_DIR="${STATE_DIR:-${OAB_CLIENT_STATE_DIR:-$HOME/.local/state/oab-client}}"
OAB_CLIENT_BIN="${OAB_CLIENT_BIN:-oab-client}"
LOG_DIR="${LOG_DIR:-$STATE_DIR/logs}"
TICK_CADENCE_SECS="${TICK_CADENCE_SECS:-}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --tick-cadence-secs)
      shift
      if [ "$#" -eq 0 ]; then
        echo "missing value for --tick-cadence-secs" >&2
        exit 2
      fi
      TICK_CADENCE_SECS="$1"
      ;;
    --tick-cadence-secs=*)
      TICK_CADENCE_SECS="${1#*=}"
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
  shift
done

mkdir -p "$STATE_DIR" "$LOG_DIR"
chmod 700 "$STATE_DIR"

# Ensure daemon is healthy (hook-check relaunches `oab-client daemon` directly if needed).
hook_args=(hook-check --state-dir "$STATE_DIR")
if [ -n "$TICK_CADENCE_SECS" ]; then
  hook_args+=(--tick-cadence-secs "$TICK_CADENCE_SECS")
fi
"$OAB_CLIENT_BIN" "${hook_args[@]}" || true

status_json=$("$OAB_CLIENT_BIN" status --state-dir "$STATE_DIR")
waiter_alive=$(printf '%s' "$status_json" | python3 -c 'import json,sys; print("1" if json.load(sys.stdin)["waiter_alive"] else "0")')

if [ "$waiter_alive" = "0" ]; then
  if command -v systemctl >/dev/null 2>&1 && systemctl --user is-enabled oab-client-waiter.service >/dev/null 2>&1; then
    systemctl --user start oab-client-waiter.service
  else
    nohup "$SCRIPT_DIR/oab-client-supervise-waiter.sh" >>"$LOG_DIR/waiter.log" 2>&1 </dev/null &
  fi
fi
