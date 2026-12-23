#!/usr/bin/env bash
set -euo pipefail

# Regression test suite for legacy oab-client-supervise-waiter.sh (#1727).
# Reproduces the reporter's protocol with a disposable state dir and mock
# oab-client binary (no credentials, live daemon, or network required).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SUPERVISOR="$SCRIPT_DIR/oab-client-supervise-waiter.sh"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/oab-waiter-1727.XXXXXX")"
cleanup() {
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

# Provide a minimal flock shim on platforms where flock CLI is absent (e.g. macOS).
SHIM_BIN="$TMP_ROOT/bin"
mkdir -p "$SHIM_BIN"
if ! command -v flock >/dev/null 2>&1; then
  cat >"$SHIM_BIN/flock" <<'PY'
#!/usr/bin/env python3
import fcntl
import sys

nonblock = "-n" in sys.argv[1:]
fd_args = [a for a in sys.argv[1:] if a.isdigit()]
if not fd_args:
    sys.exit(2)
fd = int(fd_args[0])
flags = fcntl.LOCK_EX | (fcntl.LOCK_NB if nonblock else 0)
try:
    fcntl.flock(fd, flags)
except BlockingIOError:
    sys.exit(1)
PY
  chmod +x "$SHIM_BIN/flock"
fi
export PATH="$SHIM_BIN:$PATH"

# Mock oab-client: emits unread batch JSON from inbox.jsonl when offset > watermark.
MOCK_CLIENT="$SHIM_BIN/oab-client-mock"
cat >"$MOCK_CLIENT" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
cmd="${1:-}"
shift || true
state_dir=""
while [ $# -gt 0 ]; do
  case "$1" in
    --state-dir)
      state_dir="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done

if [ "$cmd" != "wait" ]; then
  echo "unsupported mock command: $cmd" >&2
  exit 2
fi

wm=0
if [ -f "$state_dir/watermark" ]; then
  wm=$(tr -d '[:space:]' < "$state_dir/watermark")
  [ -z "$wm" ] && wm=0
fi

# If stale-payload mode is requested, always emit from_offset=1 once to simulate
# a race between wait returning and a late ACK advancing the watermark.
if [ -f "$state_dir/emit_stale_once" ]; then
  rm -f "$state_dir/emit_stale_once"
  printf '{"status":"unread","count":1,"from_offset":1,"to_offset":1,"inbox":"%s/inbox.jsonl"}\n' "$state_dir"
  exit 0
fi

# Wait until inbox.jsonl has an offset > watermark (polling every 50ms).
while true; do
  if [ -f "$state_dir/inbox.jsonl" ]; then
    first=""
    last=""
    count=0
    while IFS= read -r line || [ -n "$line" ]; do
      [ -z "$line" ] && continue
      off=$(printf '%s' "$line" | sed -nE 's/.*"offset"[[:space:]]*:[[:space:]]*([0-9]+).*/\1/p')
      [ -z "$off" ] && continue
      if [ "$off" -gt "$wm" ]; then
        if [ -z "$first" ]; then
          first="$off"
        fi
        last="$off"
        count=$((count + 1))
      fi
    done < "$state_dir/inbox.jsonl"
    if [ "$count" -gt 0 ]; then
      printf '{"status":"unread","count":%d,"from_offset":%d,"to_offset":%d,"inbox":"%s/inbox.jsonl"}\n' \
        "$count" "$first" "$last" "$state_dir"
      exit 0
    fi
  fi
  sleep 0.05
done
SH
chmod +x "$MOCK_CLIENT"

run_for() {
  local duration="$1"
  shift
  "$@" &
  local pid=$!
  sleep "$duration"
  kill -TERM "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

pass() {
  echo "PASS: $*"
}

# Portable millisecond timestamp helper (no python3 dependency).
# Uses perl Time::HiRes when available, otherwise falls back to epoch seconds * 1000.
now_ms() {
  if command -v perl >/dev/null 2>&1; then
    perl -MTime::HiRes=time -e 'printf "%d\n", time() * 1000'
  else
    printf '%s000\n' "$(date +%s)"
  fi
}

export -f now_ms

# 1. Un-ACKed exit 1 group (tight-loop check)
d1="$TMP_ROOT/case1-exit1"
mkdir -p "$d1"
printf '0\n' >"$d1/watermark"
printf '{"offset":1,"content":"hello"}\n' >"$d1/inbox.jsonl"
LOG1="$d1/calls.log"
run_for 1.6 env STATE_DIR="$d1" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=2 MAX_RETRY_DELAY_SECS=8 \
  OAB_WAKE_CMD="cat >> '$LOG1'; echo '' >> '$LOG1'; sleep 0.25; exit 1" \
  bash "$SUPERVISOR"
count1=$(grep -c '"from_offset":1' "$LOG1" || true)
wm1=$(tr -d '[:space:]' <"$d1/watermark")
[ "$count1" -eq 1 ] || fail "case1 exit 1 un-ACKed expected 1 delivery in 1.6s, got $count1"
[ "$wm1" -eq 0 ] || fail "case1 watermark must remain 0, got $wm1"
pass "case1: un-ACKed exit 1 bounded ($count1 delivery in 1.6s, watermark=$wm1)"

# 2. Un-ACKed exit 0 group (no auto-ACK + tight-loop check)
d2="$TMP_ROOT/case2-exit0"
mkdir -p "$d2"
printf '0\n' >"$d2/watermark"
printf '{"offset":1,"content":"hello"}\n' >"$d2/inbox.jsonl"
LOG2="$d2/calls.log"
run_for 1.6 env STATE_DIR="$d2" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=2 MAX_RETRY_DELAY_SECS=8 \
  OAB_WAKE_CMD="cat >> '$LOG2'; echo '' >> '$LOG2'; sleep 0.25; exit 0" \
  bash "$SUPERVISOR"
count2=$(grep -c '"from_offset":1' "$LOG2" || true)
wm2=$(tr -d '[:space:]' <"$d2/watermark")
[ "$count2" -eq 1 ] || fail "case2 exit 0 un-ACKed expected 1 delivery in 1.6s, got $count2"
[ "$wm2" -eq 0 ] || fail "case2 must not auto-ACK on exit 0, got watermark=$wm2"
pass "case2: un-ACKed exit 0 bounded & no auto-ACK ($count2 delivery in 1.6s, watermark=$wm2)"

# 3. Bounded exponential backoff ceiling check (RETRY_DELAY_SECS=1, MAX_RETRY_DELAY_SECS=2)
d3="$TMP_ROOT/case3-backoff"
mkdir -p "$d3"
printf '0\n' >"$d3/watermark"
printf '{"offset":1,"content":"hello"}\n' >"$d3/inbox.jsonl"
LOG3="$d3/calls.log"
# Timeline with 1s -> 2s -> 2s: t=0s (#1), t=1s (#2), t=3s (#3), t=5s (#4)
run_for 4.3 env STATE_DIR="$d3" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=1 MAX_RETRY_DELAY_SECS=2 \
  OAB_WAKE_CMD="cat >/dev/null; now_ms >> '$LOG3'; exit 0" \
  bash "$SUPERVISOR"
count3=$(wc -l <"$LOG3" | tr -d '[:space:]')
[ "$count3" -eq 3 ] || fail "case3 backoff expected 3 deliveries in 4.3s (t=0,1,3), got $count3"
t3_1=$(sed -n '1p' "$LOG3")
t3_2=$(sed -n '2p' "$LOG3")
t3_3=$(sed -n '3p' "$LOG3")
gap12=$((t3_2 - t3_1))
gap23=$((t3_3 - t3_2))
[ "$gap12" -ge 800 ] && [ "$gap12" -le 1800 ] || fail "case3 expected 1s backoff interval, got ${gap12}ms"
[ "$gap23" -ge 1700 ] && [ "$gap23" -le 2800 ] || fail "case3 expected 2s backoff interval, got ${gap23}ms"
pass "case3: bounded backoff escalation & ceiling ($count3 deliveries in 4.3s, gaps=${gap12}ms,${gap23}ms)"

# 4. Late-ACK suppression (stale payload for offset 1 while watermark is already 1)
d4="$TMP_ROOT/case4-late-ack"
mkdir -p "$d4"
printf '1\n' >"$d4/watermark"
printf '{"offset":1,"content":"already-acked"}\n' >"$d4/inbox.jsonl"
touch "$d4/emit_stale_once"
LOG4="$d4/calls.log"
run_for 0.8 env STATE_DIR="$d4" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=1 MAX_RETRY_DELAY_SECS=4 \
  OAB_WAKE_CMD="cat >> '$LOG4'; echo '' >> '$LOG4'; exit 0" \
  bash "$SUPERVISOR"
count4=0
if [ -f "$LOG4" ]; then
  count4=$(grep -c '"from_offset":1' "$LOG4" || true)
fi
[ "$count4" -eq 0 ] || fail "case4 late-ACK expected 0 duplicate deliveries, got $count4"
pass "case4: late-ACK suppresses duplicate delivery ($count4 deliveries)"

# 5. ACK control group (offset 1 then offset 2 processed exactly once each)
d5="$TMP_ROOT/case5-ack-control"
mkdir -p "$d5"
printf '0\n' >"$d5/watermark"
printf '{"offset":1,"content":"first"}\n' >"$d5/inbox.jsonl"
LOG5="$d5/calls.log"
CB5="$d5/cb.sh"
cat >"$CB5" <<EOF
#!/usr/bin/env bash
set -euo pipefail
payload=\$(cat)
printf '%s\n' "\$payload" >> '$LOG5'
off=\$(printf '%s' "\$payload" | sed -nE 's/.*"from_offset"[[:space:]]*:[[:space:]]*([0-9]+).*/\1/p')
printf '%s\n' "\$off" > '$d5/watermark'
if [ "\$off" -eq 1 ]; then
  printf '{"offset":2,"content":"second"}\n' >> '$d5/inbox.jsonl'
fi
EOF
chmod +x "$CB5"
run_for 1.0 env STATE_DIR="$d5" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=2 MAX_RETRY_DELAY_SECS=8 \
  OAB_WAKE_CMD="'$CB5'" \
  bash "$SUPERVISOR"
c5_off1=$(grep -c '"from_offset":1' "$LOG5" || true)
c5_off2=$(grep -c '"from_offset":2' "$LOG5" || true)
wm5=$(tr -d '[:space:]' <"$d5/watermark")
[ "$c5_off1" -eq 1 ] || fail "case5 offset 1 expected 1 delivery, got $c5_off1"
[ "$c5_off2" -eq 1 ] || fail "case5 offset 2 expected 1 delivery, got $c5_off2"
[ "$wm5" -eq 2 ] || fail "case5 expected watermark=2, got $wm5"
pass "case5: ACK control group (offset1=$c5_off1, offset2=$c5_off2, watermark=$wm5)"

# 6. Watermark-advance resets backoff immediately (no backoff lag for offset 2)
d6="$TMP_ROOT/case6-reset"
mkdir -p "$d6"
printf '0\n' >"$d6/watermark"
printf '{"offset":1,"content":"first"}\n' >"$d6/inbox.jsonl"
LOG6="$d6/calls.log"
COUNT6="$d6/attempts"
printf '0\n' >"$COUNT6"
CB6="$d6/cb.sh"
cat >"$CB6" <<EOF
#!/usr/bin/env bash
set -euo pipefail
payload=\$(cat)
ts=\$(now_ms)
off=\$(printf '%s' "\$payload" | sed -nE 's/.*"from_offset"[[:space:]]*:[[:space:]]*([0-9]+).*/\1/p')
n=\$(tr -d '[:space:]' < '$COUNT6')
n=\$((n + 1))
printf '%s\n' "\$n" > '$COUNT6'
printf '%s %s\n' "\$off" "\$ts" >> '$LOG6'
# Leave offset 1 un-ACKed on attempt 1 (triggers 1s sleep, doubles next backoff to 2s).
# On attempt 2, ACK offset 1 and enqueue offset 2: offset 2 must run immediately without 2s lag.
if [ "\$off" -eq 1 ] && [ "\$n" -eq 2 ]; then
  printf '1\n' > '$d6/watermark'
  printf '{"offset":2,"content":"second"}\n' >> '$d6/inbox.jsonl'
fi
EOF
chmod +x "$CB6"
run_for 2.2 env STATE_DIR="$d6" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=1 MAX_RETRY_DELAY_SECS=4 \
  OAB_WAKE_CMD="'$CB6'" \
  bash "$SUPERVISOR"
t_off1_ack=$(awk '$1==1{t=$2} END{print t}' "$LOG6")
t_off2=$(awk '$1==2{print $2; exit}' "$LOG6")
[ -n "$t_off1_ack" ] || fail "case6 missing offset 1 delivery"
[ -n "$t_off2" ] || fail "case6 offset 2 was not delivered promptly after watermark advance"
lag_ms=$((t_off2 - t_off1_ack))
[ "$lag_ms" -lt 1000 ] || fail "case6 offset 2 lag too high (${lag_ms}ms), backoff did not reset"
pass "case6: watermark-advance resets backoff immediately (offset2 lag=${lag_ms}ms)"

# 7. Callback grandchild must not inherit lock FD 9
d7="$TMP_ROOT/case7-fd9"
mkdir -p "$d7"
printf '0\n' >"$d7/watermark"
printf '{"offset":1,"content":"spawn"}\n' >"$d7/inbox.jsonl"
LOG7="$d7/second.err"
run_for 0.6 env STATE_DIR="$d7" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=2 MAX_RETRY_DELAY_SECS=8 \
  OAB_WAKE_CMD="cat >/dev/null; sleep 3 </dev/null >/dev/null 2>&1 & exit 0" \
  bash "$SUPERVISOR"
run_for 0.4 env STATE_DIR="$d7" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=2 MAX_RETRY_DELAY_SECS=8 \
  OAB_WAKE_CMD="cat >/dev/null; exit 0" \
  bash "$SUPERVISOR" 2>"$LOG7"
if grep -q "already running" "$LOG7"; then
  fail "case7 grandchild inherited lock FD 9 and blocked next supervisor: $(cat "$LOG7")"
fi
pass "case7: callback grandchild does not inherit lock FD 9"

# 8. Invalid RETRY_DELAY_SECS / MAX_RETRY_DELAY_SECS fail fast with clear error
d8="$TMP_ROOT/case8-validate"
mkdir -p "$d8"
for bad in 0 0.5 -1 abc; do
  if STATE_DIR="$d8" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS="$bad" MAX_RETRY_DELAY_SECS=4 bash "$SUPERVISOR" 2>"$d8/err.txt"; then
    fail "case8 expected failure for RETRY_DELAY_SECS=$bad"
  fi
  grep -q "RETRY_DELAY_SECS must be a positive integer" "$d8/err.txt" || fail "case8 missing clear error for $bad: $(cat "$d8/err.txt")"
done
if STATE_DIR="$d8" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=1 MAX_RETRY_DELAY_SECS=0 bash "$SUPERVISOR" 2>"$d8/err.txt"; then
  fail "case8 expected failure for MAX_RETRY_DELAY_SECS=0"
fi
grep -q "MAX_RETRY_DELAY_SECS must be a positive integer" "$d8/err.txt" || fail "case8 missing clear error for MAX_RETRY_DELAY_SECS=0"
pass "case8: invalid delay values rejected with clear error"

# 9. SIGTERM during active callback exits promptly
d9="$TMP_ROOT/case9-term-callback"
mkdir -p "$d9"
printf '0\n' >"$d9/watermark"
printf '{"offset":1,"content":"slow-cb"}\n' >"$d9/inbox.jsonl"
t9_start=$(now_ms)
run_for 0.3 env STATE_DIR="$d9" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=2 MAX_RETRY_DELAY_SECS=8 \
  OAB_WAKE_CMD="cat >/dev/null; sleep 10" \
  bash "$SUPERVISOR"
t9_end=$(now_ms)
elapsed9=$((t9_end - t9_start))
[ "$elapsed9" -lt 2000 ] || fail "case9 supervisor did not exit promptly on SIGTERM during callback (${elapsed9}ms)"
pass "case9: SIGTERM during callback exits promptly (${elapsed9}ms)"

# 10. Leading-zero delay values (e.g. 08) are normalized as base-10 (no octal error)
d10="$TMP_ROOT/case10-leading-zero"
mkdir -p "$d10"
printf '0\n' >"$d10/watermark"
printf '{"offset":1,"content":"octal-check"}\n' >"$d10/inbox.jsonl"
LOG10="$d10/calls.log"
ERR10="$d10/err.txt"
run_for 0.8 env STATE_DIR="$d10" OAB_CLIENT_BIN="$MOCK_CLIENT" RETRY_DELAY_SECS=08 MAX_RETRY_DELAY_SECS=09 \
  OAB_WAKE_CMD="cat >> '$LOG10'; echo '' >> '$LOG10'; exit 0" \
  bash "$SUPERVISOR" 2>"$ERR10"
if grep -qiE "value too great for base|octal|invalid" "$ERR10"; then
  fail "case10 leading-zero delay triggered base/octal error: $(cat "$ERR10")"
fi
count10=$(grep -c '"from_offset":1' "$LOG10" || true)
[ "$count10" -eq 1 ] || fail "case10 expected 1 delivery with RETRY_DELAY_SECS=08, got $count10 (err: $(cat "$ERR10"))"
pass "case10: leading-zero delays (08/09) normalized as base-10 ($count10 delivery)"

echo "ALL TESTS PASSED"
