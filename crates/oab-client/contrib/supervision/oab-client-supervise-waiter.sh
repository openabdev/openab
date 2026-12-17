#!/usr/bin/env bash
set -euo pipefail

# Layer 1 in-VM supervisor for the `oab-client wait` wake path.
# Re-arms `oab-client wait` after every wake and invokes OAB_WAKE_CMD (if set)
# with the JSON wake payload on stdin.

STATE_DIR="${STATE_DIR:-${OAB_CLIENT_STATE_DIR:-$HOME/.local/state/oab-client}}"
OAB_CLIENT_BIN="${OAB_CLIENT_BIN:-oab-client}"
OAB_WAKE_CMD="${OAB_WAKE_CMD:-}"
RETRY_DELAY_SECS="${RETRY_DELAY_SECS:-2}"

mkdir -p "$STATE_DIR"
chmod 700 "$STATE_DIR"

exec 9>"$STATE_DIR/supervisor-waiter.lock"
if ! flock -n 9; then
  echo "oab-client waiter supervisor is already running for $STATE_DIR" >&2
  exit 0
fi

stop=0
trap 'stop=1' TERM INT

while [ "$stop" -eq 0 ]; do
  set +e
  payload=$("$OAB_CLIENT_BIN" wait --state-dir "$STATE_DIR")
  rc=$?
  set -e
  if [ "$stop" -ne 0 ]; then
    break
  fi
  if [ "$rc" -eq 0 ] && [ -n "$payload" ]; then
    if [ -n "$OAB_WAKE_CMD" ]; then
      printf '%s\n' "$payload" | bash -c "$OAB_WAKE_CMD" || true
    else
      printf '%s\n' "$payload"
    fi
  else
    sleep "$RETRY_DELAY_SECS"
  fi
done
