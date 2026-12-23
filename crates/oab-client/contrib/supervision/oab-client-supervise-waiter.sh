#!/usr/bin/env bash
set -euo pipefail

# Layer 1 in-VM supervisor for the `oab-client wait` wake path (invoked by
# `oab-client-guard.sh` and the waiter systemd unit). Note: oab-client v0.3.0+
# also provides the periodic hook family (`oab-client hook-check --state-dir "$STATE_DIR"`).
#
# Re-arms `oab-client wait` after every wake and invokes OAB_WAKE_CMD (if set)
# with the JSON wake payload on stdin.
#
# Never auto-ACKs on callback exit 0. When the same offset remains un-ACKed
# (regardless of OAB_WAKE_CMD exit status), retries are paced with bounded
# exponential backoff (RETRY_DELAY_SECS up to MAX_RETRY_DELAY_SECS).
# Watermark re-read before delivery is best-effort and narrows (does not
# eliminate) the duplicate-delivery race window under at-least-once semantics.

STATE_DIR="${STATE_DIR:-${OAB_CLIENT_STATE_DIR:-$HOME/.local/state/oab-client}}"
OAB_CLIENT_BIN="${OAB_CLIENT_BIN:-oab-client}"
OAB_WAKE_CMD="${OAB_WAKE_CMD:-}"
RETRY_DELAY_SECS="${RETRY_DELAY_SECS:-2}"
MAX_RETRY_DELAY_SECS="${MAX_RETRY_DELAY_SECS:-60}"

validate_positive_int() {
  local name="$1"
  local val="$2"
  case "$val" in
    ''|*[!0-9]*)
      echo "$name must be a positive integer (got: '$val')" >&2
      exit 2
      ;;
  esac
  # Force base-10 arithmetic so leading zeros (e.g. 08, 09) are never parsed as octal.
  local normalized=$((10#$val))
  if [ "$normalized" -lt 1 ]; then
    echo "$name must be a positive integer >= 1 (got: '$val')" >&2
    exit 2
  fi
  printf -v "$name" '%d' "$normalized"
}

validate_positive_int "RETRY_DELAY_SECS" "$RETRY_DELAY_SECS"
validate_positive_int "MAX_RETRY_DELAY_SECS" "$MAX_RETRY_DELAY_SECS"

base_delay="$RETRY_DELAY_SECS"
if [ "$base_delay" -gt "$MAX_RETRY_DELAY_SECS" ]; then
  base_delay="$MAX_RETRY_DELAY_SECS"
fi

mkdir -p "$STATE_DIR"
chmod 700 "$STATE_DIR"

exec 9>"$STATE_DIR/supervisor-waiter.lock"
if ! flock -n 9; then
  echo "oab-client waiter supervisor is already running for $STATE_DIR" >&2
  exit 0
fi

stop=0
child_pid=""
trap 'stop=1; if [ -n "$child_pid" ]; then kill "$child_pid" 2>/dev/null || true; fi' TERM INT

read_watermark() {
  local wm_file="$STATE_DIR/watermark"
  if [ ! -f "$wm_file" ]; then
    printf '0\n'
    return 0
  fi
  local raw
  raw=$(tr -d '[:space:]' < "$wm_file" 2>/dev/null || true)
  if [ -z "$raw" ]; then
    printf '0\n'
    return 0
  fi
  case "$raw" in
    *[!0-9]*)
      return 1
      ;;
    *)
      printf '%s\n' "$raw"
      return 0
      ;;
  esac
}

extract_from_offset() {
  local payload="$1"
  local val
  val=$(printf '%s' "$payload" | sed -nE 's/.*"from_offset"[[:space:]]*:[[:space:]]*([0-9]+).*/\1/p')
  val="${val%%$'\n'*}"
  if [ -n "$val" ]; then
    printf '%s\n' "$val"
    return 0
  fi
  return 1
}

sleep_with_stop() {
  local secs="$1"
  [ "$secs" -le 0 ] && return 0
  [ "$stop" -ne 0 ] && return 0
  sleep "$secs" 9>&- &
  child_pid=$!
  wait "$child_pid" 2>/dev/null || true
  child_pid=""
}

wait_for_payload() {
  local tmp_file
  tmp_file=$(mktemp "${STATE_DIR}/wait-payload.XXXXXX")
  set +e
  "$OAB_CLIENT_BIN" wait --state-dir "$STATE_DIR" >"$tmp_file" 9>&- &
  child_pid=$!
  wait "$child_pid"
  local rc=$?
  child_pid=""
  set -e
  if [ "$rc" -eq 0 ]; then
    payload=$(cat "$tmp_file")
  else
    payload=""
  fi
  rm -f "$tmp_file"
  return "$rc"
}

run_wake_callback() {
  local cb_input
  cb_input=$(mktemp "${STATE_DIR}/wake-input.XXXXXX")
  printf '%s\n' "$payload" >"$cb_input"
  set +e
  bash -c "$OAB_WAKE_CMD" <"$cb_input" 9>&- &
  child_pid=$!
  wait "$child_pid" 2>/dev/null || true
  child_pid=""
  set -e
  rm -f "$cb_input"
}

last_unacked_offset=""
backoff_secs="$base_delay"

while [ "$stop" -eq 0 ]; do
  set +e
  wait_for_payload
  rc=$?
  set -e
  if [ "$stop" -ne 0 ]; then
    break
  fi
  if [ "$rc" -ne 0 ] || [ -z "$payload" ]; then
    sleep_with_stop "$base_delay"
    continue
  fi

  from_offset=$(extract_from_offset "$payload" || true)
  wm_before=$(read_watermark || true)

  # Reset backoff if the previously un-ACKed offset has been ACKed or changed.
  if [ -n "$last_unacked_offset" ]; then
    if [ -n "$wm_before" ] && [ "$last_unacked_offset" != "__unknown__" ] && [ "$wm_before" -ge "$last_unacked_offset" ]; then
      last_unacked_offset=""
      backoff_secs="$base_delay"
    elif [ -n "$from_offset" ] && [ "$from_offset" != "$last_unacked_offset" ]; then
      last_unacked_offset=""
      backoff_secs="$base_delay"
    fi
  fi

  # Best-effort watermark re-read before delivery: narrows duplicate delivery on late ACK.
  if [ -n "$from_offset" ] && [ -n "$wm_before" ] && [ "$wm_before" -ge "$from_offset" ]; then
    last_unacked_offset=""
    backoff_secs="$base_delay"
    continue
  fi

  if [ -n "$OAB_WAKE_CMD" ]; then
    run_wake_callback
  else
    printf '%s\n' "$payload"
  fi

  if [ "$stop" -ne 0 ]; then
    break
  fi

  # Never auto-ACK on callback exit 0: check the watermark written externally.
  wm_after=$(read_watermark || true)
  if [ -n "$from_offset" ] && [ -n "$wm_after" ] && [ "$wm_after" -ge "$from_offset" ]; then
    last_unacked_offset=""
    backoff_secs="$base_delay"
  elif [ -z "$from_offset" ] && [ -n "$wm_before" ] && [ -n "$wm_after" ] && [ "$wm_after" -gt "$wm_before" ]; then
    last_unacked_offset=""
    backoff_secs="$base_delay"
  else
    if [ -n "$from_offset" ]; then
      last_unacked_offset="$from_offset"
    else
      last_unacked_offset="__unknown__"
    fi
    sleep_with_stop "$backoff_secs"
    if [ "$backoff_secs" -lt "$MAX_RETRY_DELAY_SECS" ]; then
      next_backoff=$((backoff_secs * 2))
      if [ "$next_backoff" -gt "$MAX_RETRY_DELAY_SECS" ]; then
        next_backoff="$MAX_RETRY_DELAY_SECS"
      fi
      backoff_secs="$next_backoff"
    fi
  fi
done
