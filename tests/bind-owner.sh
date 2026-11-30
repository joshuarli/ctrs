#!/bin/bash
# CTRS-210: a container's chmod of a file it owns in a bind mount must not
# fail with EPERM because ctrs looked at the file with root's credentials.
#
# Virtualization.framework's virtiofs server reports the *requester's*
# credentials, not the owner of the host file, and the guest caches what the
# last lookup said. ctrs's own change notifications resolve each reported
# path with the agent's (root) credentials, so at base a non-root container
# saw its own files as root's and its chmod failed with EPERM, and a create
# in such a directory with EACCES. A lost-notification reconciliation makes
# it a burst: the host walks up to 20,000 changed entries and each one is a
# root lookup in the guest.
#
# Usage, against a scratch engine that runs the kernel under test:
#
#   CTRS_GUEST_DIR=... CTRS_DATA_DIR=... CTRS_SOCKET=... \
#   CTRS_STATE_DIR=... CTRS_TEST_FSEVENTS_GATE=$PWD/.work/tmp/gate \
#     target/release/ctrs daemon &
#   CTRS_SOCKET=... CTRS_DATA_DIR=... \
#   CTRS_DAEMON_LOG=.../logs/daemon.log \
#   CTRS_TEST_FSEVENTS_GATE=$PWD/.work/tmp/gate tests/bind-owner.sh
#
# The gate is the documented test hook (docs/design-bind-notify.md): while
# the file exists the daemon delivers no host change notification and marks
# the events undelivered, so removing it starts one reconciliation.
#
# This is the regression for guest kernel patch 0018
# (guest/kernel/patches/0018-fuse-virtiofs-keep-file-owner.patch): it fails
# on a kernel built without that patch and passes with it. The patch is not
# landed yet, so an engine built from the current tree fails this test.
set -u
SOCK=${CTRS_SOCKET:?set CTRS_SOCKET to the scratch engine socket}
DATA=${CTRS_DATA_DIR:?set CTRS_DATA_DIR to the scratch engine data directory}
LOG=${CTRS_DAEMON_LOG:?set CTRS_DAEMON_LOG to the scratch daemon log}
GATE=${CTRS_TEST_FSEVENTS_GATE:?set CTRS_TEST_FSEVENTS_GATE to the daemon test gate}
IMAGE=${CTRS_TEST_IMAGE:-alpine}
export DOCKER_HOST="unix://$SOCK"
unset DOCKER_CONTEXT
ROOT="$PWD/.work/tmp/bind-owner-$$"
if [ -e "$ROOT" ] || [ -e "$GATE" ] || [ -e "$GATE.overflow" ]; then
  echo "FAIL: fixture or gate already exists"
  exit 1
fi
mkdir -p "$(dirname "$GATE")"
mkdir -p "$ROOT/out" "$ROOT/tree"
chmod 0777 "$ROOT" "$ROOT/out"
CONTAINERS=()
cleanup() {
  for container in ${CONTAINERS[@]+"${CONTAINERS[@]}"}; do docker rm -f "$container" >/dev/null 2>&1 || :; done
  if [ -e "$GATE" ]; then unlink "$GATE"; fi
  if [ -e "$GATE.overflow" ]; then unlink "$GATE.overflow"; fi
  chmod -R u+rwX "$ROOT" 2>/dev/null || :
  rm -rf "$ROOT"
}
trap cleanup EXIT
FAIL=0
say() { printf '%s\n' "$*"; }
fail() { printf 'FAIL %s\n' "$*"; FAIL=1; }

# The churn container runs as a user that is not root, because that is the
# only user the bug can break: root holds CAP_FOWNER and CAP_DAC_OVERRIDE.
# It creates, hard-links, renames and chmods the way zig's build installs an
# artifact, and stops when the directory it writes gains .stop.
CHURN='
cd /w/out || exit 1
i=0; bad=0
while [ ! -e .stop ]; do
  echo hi > f.tmp 2>/dev/null || { echo "CREATE_FAIL $i"; bad=$((bad+1)); }
  ln f.tmp f.link 2>/dev/null || echo "LINK_FAIL $i"
  mv f.link "f.$i" 2>/dev/null || echo "MOVE_FAIL $i"
  if ! err=$(chmod 0744 "f.$i" 2>&1); then
    echo "CHMOD_FAIL $i [$err] $(stat -c "uid=%u gid=%g mode=%a" "f.$i" 2>&1)"
    bad=$((bad+1))
  fi
  rm -f f.tmp "f.$i"
  i=$((i+1))
done
echo "CHURN_ITERATIONS $i FAILURES $bad"
'

# The writer container is root and changes more entries under the bind
# mount than the host may visit in one reconciliation.
WRITER='
seq 1 25000 | xargs -P 4 -n 500 sh -c "for f; do echo x > /w/tree/\"\$f\"; done" sh
echo WRITER_DONE
'

# 1. One root lookup must not take a file away from the user that owns it.
#    A root container stats the file the churn user created; the user's
#    chmod right after must succeed.
CONTAINER="bind-owner-stat-$$"
STAT=$(docker run -d --name "$CONTAINER" -u 1000:1000 -v "$ROOT:/w" "$IMAGE" sh -c '
  cd /w/out || exit 1
  echo hi > owned
  stat -c "create uid=%u ino=%i" owned
  touch .ready
  while [ ! -e .go ]; do sleep 0.2; done
  stat -c "before uid=%u ino=%i" owned
  if chmod 0744 owned; then echo "chmod ok"; else echo "chmod failed"; fi
  stat -c "after uid=%u ino=%i mode=%a" owned
  while :; do sleep 5; done
') || { echo "FAIL: container start"; exit 1; }
CONTAINERS+=("$STAT")
for _ in $(seq 1 100); do [ -e "$ROOT/out/.ready" ] && break; sleep 0.2; done
# Past the server's attribute timeout, so the root lookup below really asks.
sleep 3
docker run --rm -v "$ROOT:/w" "$IMAGE" stat -c 'root lookup uid=%u ino=%i' /w/out/owned >"$ROOT/root-stat.log" 2>&1 || fail "root container cannot see the file"
: >"$ROOT/out/.go"
for _ in $(seq 1 100); do
  got=$(docker logs "$STAT" 2>&1)
  case $got in *"after uid="*) break ;; esac
  sleep 0.2
done
say "root view: $(cat "$ROOT/root-stat.log")"
say "user view: $(printf '%s\n' "$got" | tr '\n' ' ')"
case $got in
  *"chmod ok"*) : ;;
  *) fail "base case: a root lookup took ownership; the user's chmod was refused" ;;
esac
case $got in
  *"after uid=1000"*) : ;;
  *) fail "base case: the file's owner is not the user that created it" ;;
esac
docker rm -f "$STAT" >/dev/null 2>&1 || :
rm -f "$ROOT/out/.ready" "$ROOT/out/.go" "$ROOT/out/owned"

# 2. The overflow: 25,000 entries change under the bind mount while the
#    churn user keeps installing artifacts, and the host reconciles with the
#    loss gate lifted. Every visited entry is a root lookup in the guest.
BEFORE=$(wc -c <"$LOG")
CHURNER=$(docker run -d --name "bind-owner-churn-$$" -u 1000:1000 -v "$ROOT:/w" "$IMAGE" sh -c "$CHURN") || { echo "FAIL: churn start"; exit 1; }
CONTAINERS+=("$CHURNER")
for _ in $(seq 1 100); do docker exec "$CHURNER" test -e /w/out/f.tmp -o -e /w/out/f.0 >/dev/null 2>&1 && break; sleep 0.2; done
sleep 2
: >"$GATE"
say "writer: 25000 entries with the host's notifications withheld"
docker run --rm -v "$ROOT:/w" "$IMAGE" sh -c "$WRITER" >"$ROOT/writer.log" 2>&1 || fail "writer"
case $(cat "$ROOT/writer.log") in *WRITER_DONE*) : ;; *) fail "writer did not finish" ;; esac
unlink "$GATE"
say "gate lifted; the host reconciles"
# The flood and the echoes it carries have to run while the user churns.
took=0
for _ in $(seq 1 120); do
  if [ "$(tail -c +$((BEFORE + 1)) "$LOG" | grep -c 'reconciliation reached its entry limit')" -gt 0 ]; then took=1; break; fi
  sleep 1
done
sleep 10
: >"$ROOT/out/.stop"
for _ in $(seq 1 300); do
  docker exec "$CHURNER" test -e /w/out/.stop >/dev/null 2>&1 && break
  sleep 0.2
done
for _ in $(seq 1 300); do
  state=$(docker inspect -f '{{.State.Running}}' "$CHURNER" 2>/dev/null || echo false)
  [ "$state" = false ] && break
  sleep 1
done
CSAY=$(docker logs "$CHURNER" 2>&1)
docker rm -f "$CHURNER" >/dev/null 2>&1 || :
say "churn: $(printf '%s\n' "$CSAY" | tail -1)"
NEW=$(tail -c +$((BEFORE + 1)) "$LOG")
case $NEW in
  *"bind mount change notifications were lost"*) : ;;
  *) fail "the host never reported lost notifications; the reproduction did not reach the overflow" ;;
esac
case $NEW in
  *"bind mount reconciliation reached its entry limit"*) : ;;
  *) fail "the reconciliation never reached its entry limit; the reproduction did not reach the overflow" ;;
esac
[ "$took" = 1 ] || fail "the reconciliation limit was not reached within 2 minutes"
ITERS=$(printf '%s\n' "$CSAY" | sed -n 's/^CHURN_ITERATIONS \([0-9]*\) FAILURES \([0-9]*\)$/\1/p' | tail -1)
BAD=$(printf '%s\n' "$CSAY" | sed -n 's/^CHURN_ITERATIONS \([0-9]*\) FAILURES \([0-9]*\)$/\2/p' | tail -1)
if [ -z "$ITERS" ]; then
  fail "the churn container did not report (see $ROOT)"
elif [ "$ITERS" -lt 300 ]; then
  fail "the churn user made only $ITERS attempts; the window was not covered"
fi
case $CSAY in
  *CHMOD_FAIL*) fail "the user's chmod of its own files failed: $(printf '%s\n' "$CSAY" | grep CHMOD_FAIL | head -3 | tr '\n' ' ')" ;;
  *) : ;;
esac
say "checked: $ITERS attempts, ${BAD:-?} failures"
if [ "$FAIL" = 0 ]; then
  echo "PASS bind-owner"
else
  echo "FAIL bind-owner"
fi
exit "$FAIL"
