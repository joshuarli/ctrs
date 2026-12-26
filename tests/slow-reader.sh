#!/bin/sh
# Clients that read more slowly than a process writes (#134): for an attached
# exec, an attach and `logs -f`, the process writes 1 GiB of numbered lines
# and the reader waits PAUSE seconds (20) before it reads anything. Each case
# passes when the daemon's resident memory stays within LIMIT_MIB (64) of what
# it was idle, and the reader still gets every byte in order and the process's
# exit status. Then, for a container whose attached client reads nothing for
# PAUSE seconds (#135): a stop, an `rm -f` and a restart after it crashes
# each pass when done within STALL_LIMIT (10) seconds, not held until that
# client reads, and the client's stream ends with an error rather than
# silently. Last, execs that write 512 KiB at a time, more than the daemon
# queues for a client, whose clients read long after the process exits: one
# reading 64 KiB every 50 ms gets all 32 MiB and the exit status, and ones
# reading 64 KiB every 500 ms and 16 KiB every 330 ms, too slow to take a
# 512 KiB chunk in the 2 s the daemon allows a client that takes nothing, get
# all 8 MiB and 6 MiB.
# Runs as root on a Linux host (a VM, or a privileged container) with a
# private engine of its own, driven by `ctrs client`. The engine's containers
# go under /var/lib/ctrs, which has to hold none. Afterwards they are deleted,
# if the engine is on record there as their owner:
#
#   BIN=<dir with ctrs and ctrs-init> sh tests/slow-reader.sh
#
# IMAGE is the Alpine image the cases run: loaded from IMAGE_TAR (`docker
# save`) when that is set, else pulled when missing. The scratch
# directory, under TMPDIR, needs about 3 GiB. KEEP=1 keeps it.
# Exit status: 0 every case held, 1 one did not, 2 setup failed. Interrupted, it
# stops its engine, removes the scratch directory and dies by the signal.
set -eu
BIN=${BIN:?BIN names the directory with ctrs and ctrs-init}
IMAGE=${IMAGE:-public.ecr.aws/docker/library/alpine@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f}
PAUSE=${PAUSE:-20}
LIMIT_MIB=${LIMIT_MIB:-64}
WAIT=${WAIT:-600}
STALL_LIMIT=${STALL_LIMIT:-10}
lib=/var/lib/ctrs
for of in owner containers layers volumes; do
  if [ -n "$(ls -A "$lib/$of" 2>/dev/null)" ]; then
    echo "setup FAIL: $lib/$of is there; run this in a container or a VM without another engine's data"
    exit 2
  fi
done
work=$(mktemp -d "${TMPDIR:-/tmp}/slow-reader.XXXXXX") || exit 2
work=$(cd "$work" && pwd -P) # as the engine is on record
export CTRS_DATA_DIR="$work/data" CTRS_STATE_DIR="$work/state" CTRS_SOCKET="$work/ctrs.sock"
unset DOCKER_HOST DOCKER_CONTEXT
client() { "$BIN/ctrs" client "$@"; }

"$BIN/ctrs" daemon >"$work/daemon.log" 2>&1 &
daemon=$!
cleanup() {
  trap - EXIT
  touch "$work/stop"
  [ -z "${reader:-}" ] || kill "$reader" 2>/dev/null || true
  client rm -f sr-exec sr-attach sr-logs sr-stop sr-rm sr-restart sr-steady >/dev/null 2>&1 || true
  kill "$daemon" 2>/dev/null || true
  wait "$daemon" 2>/dev/null || true
  if [ "${KEEP:-0}" = 1 ]; then echo "kept $work and $lib"; return; fi
  # There was nothing before, and nobody but the owner puts anything there.
  if [ "$(head -n 1 "$lib/owner" 2>/dev/null)" = "$work/data" ]; then
    rm -rf --one-file-system /var/lib/ctrs/containers /var/lib/ctrs/layers /var/lib/ctrs/volumes /var/lib/ctrs/owner || echo "could not delete all of this run's data in $lib"
  else
    echo "left $lib as it is: this run's engine is not on record as its owner"
  fi
  rm -rf "$work"
}
trap cleanup EXIT
trap 'cleanup; trap - INT; kill -INT "$$"' INT
trap 'cleanup; trap - TERM; kill -TERM "$$"' TERM

i=0
until client version >/dev/null 2>&1; do
  i=$((i + 1))
  [ "$i" -le 60 ] || { echo "setup FAIL: the engine did not answer in 60 s"; tail -20 "$work/daemon.log"; exit 2; }
  sleep 1
done
if [ -n "${IMAGE_TAR:-}" ]; then
  client load -q -i "$IMAGE_TAR" >/dev/null || { echo "setup FAIL: load $IMAGE_TAR"; exit 2; }
fi
client image inspect "$IMAGE" >/dev/null 2>&1 || client pull -q "$IMAGE" >/dev/null || { echo "setup FAIL: pull $IMAGE"; exit 2; }

# 1 GiB of 1 KiB lines, each starting with its number: a byte out of place or
# missing changes the digest.
awk 'BEGIN { pad = sprintf("%1014s", ""); for (i = 1; i <= 1048576; i++) printf "%09d%s\n", i, pad }' >"$work/out" || exit 2
digest=$(sha256sum <"$work/out")
want=${digest%% *}
[ -n "$want" ] || { echo "setup FAIL: no digest of the output"; exit 2; }

rss() { awk '/^VmRSS/ { print int($2 / 1024) }' "/proc/$daemon/status" 2>/dev/null; }

# Samples the daemon's resident MiB every 0.2 s into $work/peak until $work/stop.
sample() {
  peak=0
  echo 0 >"$work/peak"
  while [ ! -e "$work/stop" ]; do
    now=$(rss) || now=
    [ -n "$now" ] || { echo gone >"$work/peak"; return; }
    if [ "$now" -gt "$peak" ]; then peak=$now; echo "$peak" >"$work/peak"; fi
    sleep 0.2
  done
}

# The slow reader: nothing for PAUSE seconds, then the digest of all of it.
slow() {
  sleep "$PAUSE"
  got=$(sha256sum) || got=
  printf '%s\n' "${got%% *}" >"$work/sum"
}

failed=0
# check NAME IDLE STATUS: the case's verdict from $work/peak, $work/sum and STATUS.
check() {
  name=$1 idle=$2 status=$3
  peak=$(cat "$work/peak")
  sum=$(cat "$work/sum" 2>/dev/null) || sum=
  verdict=ok
  case $peak in
    gone) verdict="FAIL (the daemon died)" ;;
    *) [ $((peak - idle)) -lt "$LIMIT_MIB" ] || verdict=FAIL ;;
  esac
  [ "$sum" = "$want" ] || verdict=FAIL
  [ "$status" = 7 ] || verdict=FAIL
  [ "$verdict" = ok ] || failed=1
  output=differs
  [ "$sum" = "$want" ] && output=whole
  echo "$name: daemon idle $idle MiB, peak $peak MiB (limit idle + $LIMIT_MIB), output $output, exit status $status (want 7): $verdict"
}

start_sampling() { rm -f "$work/stop" "$work/sum"; sample & sampler=$!; }
stop_sampling() { touch "$work/stop"; wait "$sampler"; }

# exec: the process writes while its client does not read.
client run -d --name sr-exec -v "$work:/w:ro" "$IMAGE" sleep 3600 >/dev/null || exit 2
sleep 1
idle=$(rss)
start_sampling
{ s=0; timeout "$WAIT" "$BIN/ctrs" client exec sr-exec sh -c 'cat /w/out; exit 7' || s=$?; echo "$s" >"$work/status"; } | slow
stop_sampling
check exec "$idle" "$(cat "$work/status")"
client rm -f sr-exec >/dev/null

# attach: `start -a` of a container that writes and exits.
client create --name sr-attach -v "$work:/w:ro" "$IMAGE" sh -c 'cat /w/out; exit 7' >/dev/null || exit 2
idle=$(rss)
start_sampling
{ s=0; timeout "$WAIT" "$BIN/ctrs" client start -a sr-attach || s=$?; echo "$s" >"$work/status"; } | slow
stop_sampling
check attach "$idle" "$(cat "$work/status")"
client rm -f sr-attach >/dev/null

# logs -f: following a container that writes and exits; its status from wait.
idle=$(rss)
start_sampling
client run -d --name sr-logs -v "$work:/w:ro" "$IMAGE" sh -c 'sleep 2; cat /w/out; exit 7' >/dev/null || exit 2
{ s=0; timeout "$WAIT" "$BIN/ctrs" client logs -f sr-logs || s=$?; echo "$s" >"$work/logs-status"; } | slow
stop_sampling
status=$(timeout 60 "$BIN/ctrs" client wait sr-logs) || status="wait failed"
[ "$(cat "$work/logs-status")" = 0 ] || status="$status (logs -f exited $(cat "$work/logs-status"))"
check "logs -f" "$idle" "$status"
client rm -f sr-logs >/dev/null

# The stalled client: attached to NAME, it reads nothing for PAUSE seconds.
# Its exit status goes to $work/attach-status, its errors to $work/attach-err.
stalled() {
  rm -f "$work/attach-status" "$work/attach-err"
  { s=0; timeout "$WAIT" "$BIN/ctrs" client attach "$1" 2>"$work/attach-err" || s=$?; echo "$s" >"$work/attach-status"; } | { sleep "$PAUSE"; cat >/dev/null; } &
  reader=$!
}

# stall_check NAME T0 STATUS: done with STATUS 0 within STALL_LIMIT seconds of
# T0, before the stalled client read anything, and the client then exited
# with the daemon's error that its stream was cut short.
stall_check() {
  took=$(($(date +%s) - $2))
  wait "$reader" || :
  attach=$(cat "$work/attach-status" 2>/dev/null) || attach=
  verdict=ok
  [ "$3" = 0 ] && [ "$took" -le "$STALL_LIMIT" ] && [ "$took" -lt "$PAUSE" ] || verdict=FAIL
  case $attach in '' | 0) verdict=FAIL ;; esac
  grep -q 'cut short' "$work/attach-err" 2>/dev/null || verdict=FAIL
  [ "$verdict" = ok ] || failed=1
  echo "$1 with a stalled client: done in $took s with status $3 (limit $STALL_LIMIT s, the client reads after $PAUSE s), the client exited $attach with \"$(head -c 200 "$work/attach-err" 2>/dev/null)\" (want the cut reported): $verdict"
}

writer='while :; do cat /w/out; done'
client run -d --name sr-stop -v "$work:/w:ro" "$IMAGE" sh -c "$writer" >/dev/null || exit 2
stalled sr-stop
sleep 3
t0=$(date +%s)
s=0
client stop -t 1 sr-stop >/dev/null || s=$?
[ "$s" != 0 ] || timeout 60 "$BIN/ctrs" client wait sr-stop >/dev/null || s=$?
stall_check "stop, then wait" "$t0" "$s"
client rm -f sr-stop >/dev/null

client run -d --name sr-rm -v "$work:/w:ro" "$IMAGE" sh -c "$writer" >/dev/null || exit 2
stalled sr-rm
sleep 3
t0=$(date +%s)
s=0
timeout 60 "$BIN/ctrs" client rm -f sr-rm >/dev/null || s=$?
stall_check "rm -f" "$t0" "$s"

# It crashes 3 s after it starts, while its output waits for the client.
t0=$(date +%s)
client run -d --name sr-restart --restart on-failure:1 -v "$work:/w:ro" "$IMAGE" sh -c 'cat /w/out & sleep 3; exit 3' >/dev/null || exit 2
stalled sr-restart
s=1
while [ $(($(date +%s) - t0)) -le $((PAUSE + 10)) ]; do
  [ "$(client inspect -f '{{.RestartCount}}' sr-restart)" -ge 1 ] && { s=0; break; }
  sleep 0.5
done
stall_check "a restart after a crash" "$t0" "$s"
client rm -f sr-restart >/dev/null

# steady NAME BYTES BLOCK PAUSE: an exec writes BYTES, 512 KiB at a time so
# that the daemon gets them in chunks that size, and exits 7, while its
# client reads BLOCK bytes at a time with PAUSE seconds between, long after
# the exit. It passes when the client is not cut and gets every byte and the
# status.
steady() {
  head -c "$2" "$work/out" >"$work/steady-want"
  : >"$work/steady-got"
  t0=$(date +%s)
  { s=0; timeout "$WAIT" "$BIN/ctrs" client exec sr-steady sh -c "dd if=/w/out bs=524288 count=$(($2 / 524288)) 2>/dev/null; exit 7" || s=$?; echo "$s" >"$work/status"; } |
    while n=$(dd bs="$3" count=1 2>/dev/null | tee -a "$work/steady-got" | wc -c) && [ "$n" -gt 0 ]; do
      sleep "$4"
    done
  took=$(($(date +%s) - t0))
  status=$(cat "$work/status")
  output=differs
  cmp -s "$work/steady-want" "$work/steady-got" && output=whole
  verdict=ok
  [ "$output" = whole ] && [ "$status" = 7 ] || { verdict=FAIL; failed=1; }
  echo "$1: $(wc -c <"$work/steady-got") of $2 bytes in $took s, output $output, exit status $status (want 7): $verdict"
}
client run -d --name sr-steady -v "$work:/w:ro" "$IMAGE" sleep 3600 >/dev/null || exit 2
steady "a reader at about 1 MiB/s" 33554432 65536 0.05
steady "a reader at about 128 KiB/s" 8388608 65536 0.5
steady "a reader at about 48 KiB/s" 6291456 16384 0.33
client rm -f sr-steady >/dev/null

cleanup
exit "$failed"
