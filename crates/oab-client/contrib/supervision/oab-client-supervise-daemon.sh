#!/usr/bin/env bash
set -euo pipefail

# Layer 1 in-VM supervisor for `oab-client daemon`.
# Usage:
#   STATE_DIR=~/.local/state/oab-client \
#   OAB_CLIENT_BIN=oab-client \
#   OAB_DAEMON_ARGS="--bot-id ... --token-file ..." \
#   ./oab-client-supervise-daemon.sh

STATE_DIR="${STATE_DIR:-${OAB_CLIENT_STATE_DIR:-$HOME/.local/state/oab-client}}"
OAB_CLIENT_BIN="${OAB_CLIENT_BIN:-oab-client}"
RESTART_DELAY_SECS="${RESTART_DELAY_SECS:-5}"

mkdir -p "$STATE_DIR"
chmod 700 "$STATE_DIR"

exec 9>"$STATE_DIR/supervisor-daemon.lock"
if ! flock -n 9; then
  echo "oab-client daemon supervisor is already running for $STATE_DIR" >&2
  exit 0
fi

stop=0
trap 'stop=1' TERM INT

# shellcheck disable=SC2206
DAEMON_ARGS=(${OAB_DAEMON_ARGS:-})

while [ "$stop" -eq 0 ]; do
  set +e
  "$OAB_CLIENT_BIN" daemon --state-dir "$STATE_DIR" "${DAEMON_ARGS[@]}"
  rc=$?
  set -e
  if [ "$stop" -ne 0 ]; then
    break
  fi
  echo "oab-client daemon exited (rc=$rc); restarting in ${RESTART_DELAY_SECS}s" >&2
  sleep "$RESTART_DELAY_SECS"
done
