#!/bin/sh
# CTRS-231 and CTRS-233: the VM's data disk when the Mac's disk fills.
#
# Virtualization.framework stores the data disk in a sparse file and fails a
# write the Mac cannot store as a virtio-blk I/O error, which makes ext4 abort
# its journal and go read-only. This script qualifies, on a disposable APFS
# volume and a private engine, that
#   1. a container that fills the data disk gets ENOSPC, with no I/O error and
#      no journal abort (on base: "Aborting journal on device vda-8");
#   2. (CTRS-237) a container that preallocates most of what it may write,
#      fills the rest and then writes into the preallocation gets ENOSPC while
#      filling and no I/O error (on base: "failed to convert unwritten extents");
#   3. (CTRS-237) when another program takes the Mac's last free space while a
#      container writes, the guest's writes wait until space returns, with no
#      I/O error, no journal abort and no lost data;
#   4. while the guest's writes wait, /info and `ctrs engine status` answer
#      and say why, `docker run` (CTRS-249), `exec`, `pull` and `build`
#      (CTRS-255) fail at once and say why,
#      `ctrs engine stop` returns within its 150 s, the next boot replays
#      the journal and mounts the disk read-write even with the Mac
#      still full, check-disk refuses until space returns and then finds the
#      disk clean, and files synced before the stall are intact;
#   5. when something else fills the Mac's volume, /info, `ctrs engine status`
#      and the daemon log warn, a new container fails at once with ENOSPC and
#      says why, and writes succeed again once space returns;
#   6. a disk that records an ext4 error boots read-only and the engine says
#      so; with e2fsck installed (brew install e2fsprogs), `ctrs engine
#      check-disk` finds the record and `ctrs engine repair-disk` clears it,
#      keeping the disk it replaces.
#
# Usage, on a Mac with about VOLUME_GIB GiB free, from the checkout:
#   CTRS=target/release/ctrs CTRS_GUEST_DIR=guest/out sh tests/data-disk.sh
# CTRS_GUEST_DIR holds Image, initramfs.cpio and the data.img template.
# VOLUME_GIB (default 8) sizes the disposable volume; case 2 needs the guest's
# allowance, the volume's free space less 2 GiB, to exceed those 2 GiB.
# CTRS_TEST_IMAGE names the image (default
# public.ecr.aws/docker/library/alpine:3.22), and CTRS_TEST_PULL_IMAGE another
# one that case 4 pulls (default public.ecr.aws/docker/library/busybox:1.37);
# CTRS_BUILDX is the docker-buildx plugin binary (default Homebrew's); WORK (default
# .work/tmp/data-disk-PID) holds the volume, the engine's data, state and
# socket, and is removed on exit. CTRS_CPUS and CTRS_MEMORY_MIB pass through.
# Exits 0 when every check passes, 1 otherwise.
set -eu
[ "$(uname)" = Darwin ] || { echo "SKIP: the data disk is the Mac's VM disk"; exit 0; }
abs() { case $1 in /*) printf '%s' "$1" ;; *) printf '%s/%s' "$PWD" "$1" ;; esac; }
LIB=$(abs "$(dirname "$0")/lib")
CTRS=$(abs "${CTRS:-target/release/ctrs}")
GUEST=$(abs "${CTRS_GUEST_DIR:-guest/out}")
IMAGE=${CTRS_TEST_IMAGE:-public.ecr.aws/docker/library/alpine:3.22}
PULL_IMAGE=${CTRS_TEST_PULL_IMAGE:-public.ecr.aws/docker/library/busybox:1.37}
# `ctrs client build` runs buildx, which case 4 needs.
BUILDX=${CTRS_BUILDX:-/opt/homebrew/lib/docker/cli-plugins/docker-buildx}
GIB=${VOLUME_GIB:-8}
WORK=$(abs "${WORK:-.work/tmp/data-disk-$$}")
MNT=$WORK/mnt
DATA=$WORK/data
SOCK=$WORK/ctrs.sock
CONSOLE=$DATA/vm-console.log
LOG=$WORK/state/logs/daemon.log
for f in "$CTRS" "$GUEST/Image" "$GUEST/initramfs.cpio" "$GUEST/data.img" "$BUILDX"; do
  [ -f "$f" ] || { echo "FAIL: $f is missing"; exit 1; }
done
[ ! -e "$WORK" ] || { echo "FAIL: $WORK exists"; exit 1; }
[ ${#SOCK} -lt 100 ] || { echo "FAIL: the socket path $SOCK is too long; set WORK"; exit 1; }
export CTRS_DATA_DIR="$DATA" CTRS_SOCKET="$SOCK" CTRS_STATE_DIR="$WORK/state" CTRS_GUEST_DIR="$GUEST" CTRS_IDLE_SECS=0
export DOCKER_HOST="unix://$SOCK" DOCKER_CONFIG="$WORK/docker-config"
unset DOCKER_CONTEXT

FAIL=0
DPID=
ATTACHED=
out=
say() { printf '\n=== %s\n' "$*"; }
check() {
  name=$1
  shift
  if "$@"; then printf 'ok   %s\n' "$name"; else printf 'FAIL %s\n' "$name"; FAIL=1; fi
}
# Waits up to $1 seconds for the command after it to succeed.
within() {
  t=$1
  shift
  until "$@"; do
    t=$((t - 1))
    [ "$t" -gt 0 ] || return 1
    sleep 1
  done
}
d() { "$CTRS" client "$@"; }
# Runs a container; its output and error are in $out.
run() {
  out=$(d run --rm "$@" 2>&1) || :
  printf '%s\n' "$out" | tail -3
}
# Runs a command; its output is in $out, and it passes if the command exits $1.
exits() {
  code=$1
  shift
  rc=0
  out=$("$@" 2>&1) || rc=$?
  printf '%s\n' "$out" | tail -3
  [ "$rc" = "$code" ]
}
# Like exits, but a command still running after $1 seconds is killed and fails.
exits_within() {
  secs=$1
  code=$2
  shift 2
  "$@" >"$WORK/within.out" 2>&1 &
  pid=$!
  (sleep "$secs" && kill -9 "$pid" 2>/dev/null) &
  killer=$!
  rc=0
  wait "$pid" || rc=$?
  kill "$killer" 2>/dev/null || :
  out=$(cat "$WORK/within.out")
  printf '%s\n' "$out" | tail -3
  [ "$rc" = "$code" ]
}
# docker run fails within 10 s and says why, $1 times, 5 s apart.
runs_refused() {
  n=$1
  while [ "$n" -gt 0 ]; do
    exits_within 10 125 "$CTRS" client run --rm "$IMAGE" true || return 1
    has "$out" "ctrs leaves 2.0 GiB of it unused" || return 1
    n=$((n - 1))
    sleep 5
  done
}
# The command exits $1 within 10 s and says why: exec, pull and build too
# refuse while the Mac is full (CTRS-255).
refused() {
  code=$1
  shift
  exits_within 10 "$code" "$@" || return 1
  has "$out" "ctrs leaves 2.0 GiB of it unused"
}
# grep's own failures (exit 2) count against "has" and "lacks" alike.
has() { printf '%s' "$1" | grep -q -- "$2"; }
lacks() {
  rc=0
  printf '%s' "$1" | grep -q -- "$2" || rc=$?
  [ "$rc" = 1 ]
}
out_has() { has "$out" "$1"; }
console() { cat "$CONSOLE"; }
console_has() { text=$(console) && has "$text" "$1"; }
console_lacks() { text=$(console) && lacks "$text" "$1"; }
# The console's line count, and whether it gained a line with $2 after line $1.
console_mark() {
  lines=$(wc -l <"$CONSOLE")
  printf '%s' "$((lines))"
}
console_has_after() { text=$(tail -n "+$(($1 + 1))" "$CONSOLE") && has "$text" "$2"; }
log_has() { text=$(cat "$LOG") && has "$text" "$1"; }
info() { curl --fail -s -m 10 --unix-socket "$SOCK" http://localhost/info; }
info_has() { text=$(info) && has "$text" "$1"; }
info_lacks() { text=$(info) && lacks "$text" "$1"; }
status_has() { text=$("$CTRS" engine status) && has "$text" "$1"; }
avail_mib() {
  space=$(df -Pk "$MNT")
  printf '%s\n' "$space" | awk 'NR == 2 { print int($4 / 1024) }'
}
inode() {
  listing=$(ls -i "$1")
  printf '%s\n' "$listing" | awk '{ print $1 }'
}
# The Mac's volume has its space back but for what the guest keeps.
returned() { [ "$(avail_mib)" -gt $((START_MIB - 512)) ]; }
unchanged_since() { [ -z "$(find "$1" -newer "$2")" ]; }
have_e2fsck() { command -v e2fsck >/dev/null || [ -x "${HOMEBREW_PREFIX:-/opt/homebrew}/opt/e2fsprogs/sbin/e2fsck" ]; }
start() {
  "$CTRS" daemon >>"$WORK/daemon.out" 2>&1 &
  DPID=$!
  within 60 d version >/dev/null 2>&1 || { echo "FAIL: the engine did not answer"; exit 1; }
}
stop() {
  "$CTRS" engine stop >/dev/null
  wait "$DPID"
  DPID=
}
cleanup() {
  if [ -n "$DPID" ]; then stop || :; fi
  if [ -n "$ATTACHED" ]; then hdiutil detach -quiet -force "$MNT" || :; fi
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

say "a disposable ${GIB} GiB APFS volume holds the data disk"
mkdir -p "$MNT" "$DATA" "$DOCKER_CONFIG/cli-plugins"
ln -s "$BUILDX" "$DOCKER_CONFIG/cli-plugins/docker-buildx"
hdiutil create -quiet -size "${GIB}g" -type SPARSE -fs APFS -volname ctrs-data-disk "$WORK/volume"
hdiutil attach -quiet -nobrowse -mountpoint "$MNT" "$WORK/volume.sparseimage"
ATTACHED=1
mkdir "$MNT/vm"
ln -s "$MNT/vm" "$DATA/vm"
python3 -I "$LIB/sparse_copy.py" "$GUEST/data.img" "$MNT/vm/data.img"
START_MIB=$(avail_mib)
echo "volume: $START_MIB MiB free"
start
d pull -q "$IMAGE" >/dev/null || { echo "FAIL: pull $IMAGE"; exit 1; }
check "the guest holds the data disk's writes to the Mac's free space" within 10 console_has 'writes to the data disk stop 2.0 GiB short'

say "1. a container fills the data disk"
# dd reports to the container's stderr: a file for it would be on the full disk.
run "$IMAGE" sh -c 'i=0; while dd if=/dev/urandom of=/f$i bs=1M count=64 2>/dev/null; do i=$((i+1)); done; dd if=/dev/zero of=/last bs=1M count=1; echo "errors_count=$(cat /sys/fs/ext4/vda/errors_count)"'
echo "volume: $(avail_mib) MiB free"
check "the filling container got ENOSPC" out_has "No space left on device"
check "ext4 recorded no error" out_has "errors_count=0"
check "the data disk saw no I/O error" console_lacks "I/O error, dev vda"
check "ext4 aborted no journal" console_lacks "Aborting journal"
# The guest returns the container's freed blocks to the Mac 5 s after it is removed.
check "the removed container's space returns to the Mac" within 30 returned

say "2. a container writes into space it preallocated"
sleep 2
# fallocate takes 80% of what the guest may still write, which is more than
# the 2 GiB the guest leaves free on the Mac, then dd fills the rest.
run "$IMAGE" sh -c 'avail=$(df -k / | awk "NR == 2 { print int(\$4 / 1024) }"); pre=$((avail * 8 / 10)); echo "preallocating $pre MiB"; [ "$pre" -gt 2048 ] && fallocate -l "${pre}m" /pre && echo preallocated; i=0; while dd if=/dev/urandom of=/f$i bs=1M count=64 2>/dev/null; do i=$((i+1)); done; dd if=/dev/zero of=/last bs=1M count=1; dd if=/dev/urandom of=/pre bs=1M count="$pre" conv=notrunc,fsync 2>/dev/null && echo "wrote the preallocation"; echo "errors_count=$(cat /sys/fs/ext4/vda/errors_count)"'
echo "volume: $(avail_mib) MiB free"
check "the container preallocated more than the headroom" out_has preallocated
check "filling the rest got ENOSPC" out_has "No space left on device"
check "the container wrote its preallocation" out_has "wrote the preallocation"
check "ext4 recorded no error" out_has "errors_count=0"
check "the data disk saw no I/O error" console_lacks "I/O error, dev vda"
check "ext4 aborted no journal" console_lacks "Aborting journal"

say "3. another program takes the Mac's last free space while a container writes"
within 30 returned || echo "the Mac's volume has $(avail_mib) MiB free"
# The guest samples the Mac's free space every second.
sleep 2
# The writer checks its files against what it wrote once they are read back
# from the disk, so a write the Mac dropped shows as a difference.
d run -d --privileged --name writer "$IMAGE" sh -c 'echo writing; i=0; while dd if=/dev/urandom of=/f$i bs=1M count=32 2>/dev/null; do i=$((i+1)); done; sums=$(sha256sum /f*); sync && echo synced; echo 3 > /proc/sys/vm/drop_caches; printf "%s\n" "$sums" | sha256sum -c - >/dev/null && echo "files intact"; echo "errors_count=$(cat /sys/fs/ext4/vda/errors_count)"; echo "checked $(ls /f* | wc -l) files"; sleep 600' >/dev/null || :
writer_has() { text=$(d logs writer 2>&1) && has "$text" "$1"; }
within 60 writer_has writing || echo "the writer did not start"
sleep 1
python3 -I "$LIB/take_space.py" "$MNT/ballast" 16
echo "volume: $(avail_mib) MiB free"
check "the guest's writes wait for space" within 30 console_has "the host failed a write"
rm -f "$MNT/ballast"
check "the writer's data reaches the disk once space returns" within 60 writer_has synced
# The writer reads every file back from the disk, which takes longer the more it wrote.
within 300 writer_has checked || echo "the writer did not finish reading its files back"
d logs writer 2>&1 | tail -3
check "no file lost a write" writer_has "files intact"
check "ext4 recorded no error" writer_has "errors_count=0"
check "the data disk saw no I/O error" console_lacks "I/O error, dev vda"
check "ext4 aborted no journal" console_lacks "Aborting journal"
d rm -f writer >/dev/null

say "4. the engine stops and starts while the guest's writes wait"
within 30 returned || echo "the Mac's volume has $(avail_mib) MiB free"
sleep 2
# A running builder is where a build would wait: the stall must refuse it
# before it reaches BuildKit. The second context is not cached.
mkdir "$WORK/ctx-built" "$WORK/ctx-refused"
printf 'FROM %s\nRUN echo built > /built\n' "$IMAGE" >"$WORK/ctx-built/Dockerfile"
printf 'FROM %s\nRUN echo refused > /refused\n' "$IMAGE" >"$WORK/ctx-refused/Dockerfile"
check "a build works before the stall, which starts the builder" exits 0 "$CTRS" client build -q -t ctrs-data-disk-built "$WORK/ctx-built"
run -v keep:/keep "$IMAGE" sh -c 'for i in 1 2 3 4; do dd if=/dev/urandom of=/keep/k$i bs=1M count=32 2>/dev/null; done; sha256sum /keep/k* > /keep/sums && sync && echo kept'
check "files are synced before the stall" out_has kept
d run -d --name stalled "$IMAGE" sh -c 'echo writing; i=0; while dd if=/dev/urandom of=/f$i bs=1M count=32 2>/dev/null; do i=$((i+1)); done; sleep 600' >/dev/null || :
stalled_has() { text=$(d logs stalled 2>&1) && has "$text" "$1"; }
within 60 stalled_has writing || echo "the writer did not start"
sleep 1
since=$(console_mark)
python3 -I "$LIB/take_space.py" "$MNT/ballast" 16
check "the guest's writes wait for space" within 30 console_has_after "$since" "the host failed a write"
check "/info answers and says why" within 10 info_has "the VM's writes wait for space"
check "ctrs engine status says why" status_has "^ctrs: warning: .*the VM's writes wait for space"
check "docker ps answers" exits 0 d ps
# Once the journal's commit waits on a write the Mac cannot store, the agent
# could wait in it making a new container's directories and answer nothing
# more; whether a start reached that wait depended on what the commit held.
check "docker run fails within 10 s and says why, 5 times in 25 s" runs_refused 5
# exec, pull and build each can wait on the same commit (CTRS-255).
check "docker exec fails within 10 s and says why" refused 1 "$CTRS" client exec stalled true
check "docker pull fails within 10 s and says why" refused 1 "$CTRS" client pull "$PULL_IMAGE"
check "and downloaded nothing first" lacks "$out" "Download complete"
check "docker build fails within 10 s and says why" refused 1 "$CTRS" client build -q -t ctrs-data-disk-refused "$WORK/ctx-refused"
began=$(date +%s)
check "ctrs engine stop succeeds" exits 0 "$CTRS" engine stop
wait "$DPID" || :
DPID=
check "within the 150 s it allows" test $(($(date +%s) - began)) -le 150
check "the daemon stopped the VM that could not power off" log_has "the VM did not power off in 10 s"
if have_e2fsck; then
  check "check-disk refuses while the Mac is full" exits 1 "$CTRS" engine check-disk
  check "and says why" out_has "free at least 2.0 GiB on it first"
fi
start
run "$IMAGE" true
check "with the Mac still full, the next boot refuses a new container and says why" out_has "ctrs leaves 2.0 GiB of it unused"
check "replays the journal" within 30 console_has "recovery complete"
check "and mounts the data disk read-write" console_has "r/w with ordered data mode"
stop
rm -f "$MNT/ballast"
if have_e2fsck; then
  check "check-disk finds the disk clean once space returns" exits 0 "$CTRS" engine check-disk
fi
start
run -v keep:/keep "$IMAGE" sh -c 'cd /keep && sha256sum -c sums >/dev/null && echo intact; grep " /keep " /proc/mounts; echo "errors_count=$(cat /sys/fs/ext4/vda/errors_count)"'
check "files synced before the stall are intact" out_has intact
check "the data disk is read-write" out_has " ext4 rw,"
check "ext4 recorded no error" out_has "errors_count=0"
check "ext4 aborted no journal" console_lacks "Aborting journal"
d rm -f stalled >/dev/null
d volume rm keep >/dev/null

say "5. another program fills the Mac's volume"
within 30 returned || echo "the Mac's volume has $(avail_mib) MiB free"
sleep 2
since=$(console_mark)
fill=$(($(avail_mib) - 1024))
[ "$fill" -le 0 ] || dd if=/dev/zero of="$MNT/ballast" bs=1048576 count="$fill" 2>/dev/null
echo "volume: $(avail_mib) MiB free"
check "/info warns that the Mac's disk is full" within 5 info_has "the Mac's disk has"
check "ctrs engine status warns" status_has "^ctrs: warning: the Mac's disk has"
run "$IMAGE" sh -c 'echo x > /x'
check "a new container fails with ENOSPC and says why" out_has "ctrs leaves 2.0 GiB of it unused"
check "the guest says writes are held" within 5 console_has_after "$since" "writes to the data disk fail with ENOSPC"
check "the daemon log warns" within 15 log_has '"msg":"data disk"'
since=$(console_mark)
rm -f "$MNT/ballast"
check "the guest takes writes again" within 10 console_has_after "$since" "the data disk takes writes again"
run "$IMAGE" sh -c 'echo x > /x && echo wrote; echo "errors_count=$(cat /sys/fs/ext4/vda/errors_count)"'
check "a container writes once space returns" out_has wrote
check "ext4 still recorded no error" out_has "errors_count=0"
check "/info no longer warns" info_lacks "the Mac's disk has"
check "the daemon log says it recovered" within 15 log_has '"msg":"data disk recovered"'
check "ext4 aborted no journal" console_lacks "Aborting journal"

say "6. ext4 records an error on the data disk"
run --privileged "$IMAGE" sh -c 'echo ctrs-qualification > /sys/fs/ext4/vda/trigger_fs_error && echo triggered'
check "an ext4 error was triggered" out_has triggered
check "/info says the disk records an error" within 10 info_has "the VM's data disk records"
check "check-disk refuses while the engine runs" exits 1 "$CTRS" engine check-disk
check "and says why" out_has "the engine is running"
stop
start
run "$IMAGE" sh -c 'echo x > /x'
check "the disk boots read-only and says so" console_has "it is mounted read-only until"
check "a new container fails and names check-disk" out_has "ctrs engine check-disk"
check "ctrs engine status warns" status_has "^ctrs: warning: the VM's data disk records"
stop

say "7. check and repair the disk"
if have_e2fsck; then
  before=$(inode "$MNT/vm/data.img")
  touch "$WORK/checked"
  check "check-disk finds the recorded error and exits 1" exits 1 "$CTRS" engine check-disk
  check "and names repair-disk" out_has "ctrs engine repair-disk"
  check "check-disk left the disk as it was" unchanged_since "$MNT/vm/data.img" "$WORK/checked"
  check "repair-disk succeeds" exits 0 "$CTRS" engine repair-disk
  check "repair-disk keeps the disk it replaced" test "$(inode "$MNT/vm/data.img.before-repair")" = "$before"
  check "check-disk finds the repaired disk clean" exits 0 "$CTRS" engine check-disk
  check "a second repair keeps the first one's backup" exits 1 "$CTRS" engine repair-disk
  check "and says why" out_has "is there from an earlier repair"
  start
  run "$IMAGE" sh -c 'echo x > /x && echo wrote'
  check "a container writes on the repaired disk" out_has wrote
  check "/info has no warning" info_has '"Warnings":\[\]'
  stop
else
  echo "SKIP 7: e2fsck is not installed (brew install e2fsprogs)"
fi

if [ "$FAIL" = 0 ]; then echo PASS; else echo FAIL; fi
exit "$FAIL"
