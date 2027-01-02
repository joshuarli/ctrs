#!/bin/sh
# Docker create and update fields, each checked by its effect inside the
# container rather than by the request succeeding. Every expectation is what
# Docker Engine 29 does on the same kernel; run it against both engines:
#
#   CTRS_SOCKET=/path/to/ctrs.sock tests/compat-semantics.sh [SECTION...]
#   CTRS_SOCKET=/var/run/docker.sock tests/compat-semantics.sh   # the reference
#
# Sections: resources update namespaces security seccomp logging mounts fields
# commit images limits devices init stop state programs volumes logs import
# build networks top events names order sizes rootfs terminal copy info transfer
# api.
# The engine section runs only when named, with ENGINE_RESTART set to a
# command that stops the engine, starts it and returns once it answers.
# The engine host's root mount must be shared, as on Docker Desktop, in the
# ctrs VM and in a dind host after `mount --make-rshared /`. Needs docker,
# curl and a fetch of Docker's default seccomp profile. Exits non-zero if any
# check fails.

set -u
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 1
H=$here/compat
if [ -z "${TMPDIR:-}" ]; then
  TMPDIR=$here/../.work/tmp
  mkdir -p "$TMPDIR" || exit 1
  export TMPDIR
fi
SOCK=${CTRS_SOCKET:?set CTRS_SOCKET to the engine socket}
DOCKER_HOST="unix://$SOCK"
export DOCKER_HOST
unset DOCKER_CONTEXT DOCKER_DEFAULT_PLATFORM
D=docker
# The pulls from public.ecr.aws wait out its rate limit; the waits are announced past the captured output.
. "$here/lib/pull-retry.sh"
CTRS_TEST_PULL_NOTICE_FD=8
export CTRS_TEST_PULL_NOTICE_FD
exec 8>&2
I=alpine:3.23
PY=python:3.13-alpine
SECCOMP_DEFAULT_URL=https://raw.githubusercontent.com/moby/profiles/seccomp/v0.3.0/seccomp/default.json
ENGINE=$($D version --format '{{.Server.Platform.Name}}') || exit 1
PULL_HOST=${CTRS_TEST_MIRROR:-}
PULL_HOST=${PULL_HOST%:*}
PULL_HOST=${PULL_HOST:-docker.io}
NCPU=$($D info --format '{{.NCPU}}') || exit 1
CLI=$($D version --format '{{.Client.Version}}') || exit 1
# The expectations are the Docker CLI 29's: an older one sends "Ulimits": []
# for no --ulimit and lists images without their in-use mark, so which
# docker a shell's PATH finds first would decide those checks.
case ${CLI%%.*} in
  2[0-8] | 1[0-9] | [0-9])
    printf 'compat-semantics: %s is the Docker CLI %s; put the Docker CLI 29 or later first on PATH\n' "$(command -v $D)" "$CLI" >&2
    exit 1
    ;;
esac
printf 'Engine: %s, %s CPUs, CLI %s\n' "$ENGINE" "$NCPU" "$CLI"
# On macOS the engine is the ctrs VM, and its guest kernel's options and
# devices are part of the qualified platform. On a Linux host the engine is
# the machine: containers run on the host's kernel, see the host's devices,
# and share the host's uids, so an expectation that is the VM's shape is
# taken from the host here (and a check whose subject the host does not have
# is skipped, naming the host). Docker on such a host behaves the host's way
# too, so these are differences between hosts, not between engines.
LINUX_HOST=0
[ "$(uname -s)" = Linux ] && LINUX_HOST=1
# The engine's root disk: /dev/vda in the VM, this machine's on a host. The
# Linux cell runs the suites in containers whose root is an overlay, so it
# names the loop-backed disk it gave the engine in CTRS_TEST_DISK; that is the
# device the containers' writes reach, so the device throttles act on it.
DISK=/dev/vda
if [ -n "${CTRS_TEST_DISK:-}" ]; then
  [ -b "$CTRS_TEST_DISK" ] || { printf 'compat-semantics: CTRS_TEST_DISK=%s is not a block device\n' "$CTRS_TEST_DISK" >&2; exit 1; }
  DISK=$CTRS_TEST_DISK
elif [ "$LINUX_HOST" = 1 ]; then
  root_src=$(findmnt -no SOURCE / 2>/dev/null || true)
  case $root_src in
    /dev/*) DISK=$(lsblk -no PKNAME "$root_src" 2>/dev/null | head -1 || true); [ -n "$DISK" ] && DISK=/dev/$DISK || DISK=$(printf '%s' "$root_src" | sed 's/[0-9]*$//; s/p$//') ;;
  esac
fi
# What the host's kernel has and ctrs cannot add: the io controller's weight
# file (iocost's io.weight, or BFQ's io.bfq.weight, which runc and ctrs write
# instead when it exists), an NFS client.
io_weight_file=io.weight
have_io_weight=1
have_nfs_client=0
if [ "$LINUX_HOST" = 1 ]; then
  if [ -f /sys/fs/cgroup/io.weight ]; then :
  elif [ -f /sys/fs/cgroup/io.bfq.weight ]; then io_weight_file=io.bfq.weight
  else have_io_weight=0
  fi
  # The client may be built in, loaded, or a module the mount would load.
  { grep -qx nfs /proc/filesystems 2>/dev/null || grep -q '^nfs ' /proc/modules 2>/dev/null ||
    ls /lib/modules/"$(uname -r)"/kernel/fs/nfs/nfs.ko* >/dev/null 2>&1; } && have_nfs_client=1
fi
PASS=0
FAIL=0
SKIP=0
FAILED=
SECTIONS=" $* "
TAB=$(printf '\t')

# Output of a command, stdout and stderr, CRs dropped, lines joined by '|';
# the status is the command's.
capture() {
  capture_out=$("$@" 2>&1)
  capture_status=$?
  printf '%s' "$capture_out" | tr -d '\r' | tr '\n' '|'
  return "$capture_status"
}

pass() { PASS=$((PASS + 1)); }
fail() {
  FAIL=$((FAIL + 1))
  FAILED="$FAILED  failed: $1
"
  printf '  FAIL %s\n    want: %s\n    got:  %.600s\n' "$1" "$2" "$3"
}

# eq NAME WANT COMMAND... : the command succeeds and its joined output is WANT.
eq() {
  eq_name=$1 eq_want=$2
  shift 2
  eq_got=$(capture "$@")
  eq_status=$?
  if [ "$eq_status" = 0 ] && [ "$eq_got" = "$eq_want" ]; then pass; else fail "$eq_name" "$eq_want" "exit $eq_status: $eq_got"; fi
}

# has NAME WANT COMMAND... : the command succeeds and its output contains WANT.
has() {
  has_name=$1 has_want=$2
  shift 2
  has_got=$(capture "$@")
  has_status=$?
  case $has_status:$has_got in
    0:*"$has_want"*) pass ;;
    *) fail "$has_name" "$has_want" "exit $has_status: $has_got" ;;
  esac
}

# matches NAME REGEX COMMAND... : the command succeeds and its output matches the extended REGEX.
matches() {
  matches_name=$1 matches_want=$2
  shift 2
  matches_got=$(capture "$@")
  matches_status=$?
  if [ "$matches_status" = 0 ] && printf '%s\n' "$matches_got" | grep -Eq -- "$matches_want"; then
    pass
  else
    fail "$matches_name" "/$matches_want/" "exit $matches_status: $matches_got"
  fi
}

# fails NAME WANT COMMAND... : the command fails and its output contains WANT.
fails() {
  fails_name=$1 fails_want=$2
  shift 2
  fails_got=$(capture "$@")
  fails_status=$?
  case $fails_status:$fails_got in
    0:*) fail "$fails_name" "failure with: $fails_want" "exit 0: $fails_got" ;;
    *"$fails_want"*) pass ;;
    *) fail "$fails_name" "failure with: $fails_want" "exit $fails_status: $fails_got" ;;
  esac
}

skip() {
  SKIP=$((SKIP + 1))
  printf '  SKIP %s (%s)\n' "$1" "$2"
}

want() {
  case $SECTIONS in
    "  " | *" $1 "*) return 0 ;;
    *) return 1 ;;
  esac
}

# A section that runs only when named.
named_section() {
  case $SECTIONS in
    *" $1 "*) return 0 ;;
    *) return 1 ;;
  esac
}

section() { printf '\n== %s\n' "$1"; }

# The Engine API itself, for fields the CLI has no flag for.
api() {
  if [ -n "${3:-}" ]; then
    curl -sS --unix-socket "$SOCK" -X "$1" -H 'Content-Type: application/json' -d "$3" "http://engine/v1.47$2"
  else
    curl -sS --unix-socket "$SOCK" -X "$1" "http://engine/v1.47$2"
  fi
}

# PUT of a tar file to a container's filesystem; prints the HTTP status, then any error body.
api_archive() {
  curl -sS --unix-socket "$SOCK" -X PUT -H 'Content-Type: application/x-tar' --data-binary "@$2" -w '%{http_code}' "http://engine/v1.47/containers/$1/archive?$3"
}

# The status of a request and its body, newlines dropped: said METHOD PATH [JSON].
said() { said_at 1.47 "$@"; }

# The same at API version V: said_at V METHOD PATH [JSON].
said_at() {
  said_file=$(mktemp "$TMPDIR/cs-said.XXXXXXXX") || return 1
  if [ -n "${4:-}" ]; then
    said_code=$(curl -sS --unix-socket "$SOCK" -o "$said_file" -w '%{http_code}' -X "$2" -H 'Content-Type: application/json' -d "$4" "http://engine/v$1$3")
  else
    said_code=$(curl -sS --unix-socket "$SOCK" -o "$said_file" -w '%{http_code}' -X "$2" "http://engine/v$1$3")
  fi
  said_status=$?
  if [ "$said_status" = 0 ]; then
    said_body=$(tr -d '\n' <"$said_file") || said_status=$?
    if [ "$said_status" = 0 ]; then
      printf '%s %s' "$said_code" "$said_body"
    fi
  fi
  rm -f "$said_file"
  return "$said_status"
}

# A response's status line and the named headers, sorted: heard V PATH HEADER...
heard() {
  heard_v=$1 heard_path=$2
  shift 2
  heard_head=$(curl -sS --unix-socket "$SOCK" -D - -o /dev/null "http://engine/v$heard_v$heard_path") || return 1
  heard_head=$(printf '%s\n' "$heard_head" | tr -d '\r')
  printf '%s\n' "$heard_head" | head -1 | cut -d' ' -f2
  for h in "$@"; do printf '%s\n' "$heard_head" | grep -i "^$h:"; done
}

start_said() {
  start_said_code=$(curl -sS --unix-socket "$SOCK" -o "$TMPDIR/cs-start-said" -w '%{http_code}' -X POST "http://engine/v1.47/containers/$1/start")
  printf '%s %s' "$start_said_code" "$(tr -d '\n' <"$TMPDIR/cs-start-said")"
  rm -f "$TMPDIR/cs-start-said"
}

# Creates, starts, waits for and removes a container from a raw create body;
# prints the create or start error, else the container's output.
api_run() {
  api_run_r=$(api POST /containers/create "$1") || return 1
  api_run_id=$(printf '%s' "$api_run_r" | sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
  if [ -z "$api_run_id" ]; then
    printf '%s\n' "$api_run_r"
    return 1
  fi
  api_run_s=$(api POST "/containers/$api_run_id/start")
  if [ -n "$api_run_s" ]; then
    printf '%s\n' "$api_run_s"
    api DELETE "/containers/$api_run_id?force=1" >/dev/null
    return 1
  fi
  api POST "/containers/$api_run_id/wait" >/dev/null
  $D logs "$api_run_id" 2>&1
  api_run_status=$?
  api DELETE "/containers/$api_run_id?force=1" >/dev/null
  return "$api_run_status"
}

# What the engine host's PID 1 sees: the VM for ctrs, the machine (or dind
# container) dockerd runs in for Docker. The VM has no shell to run there.
host_cat() { $D run --rm --privileged --pid host "$I" cat "/proc/1/$1"; }

# The engine host's own namespace of a kind, as its PID 1 has it.
host_ns() { $D run --rm --privileged --pid host "$I" readlink "/proc/1/ns/$1"; }

# A Python helper from tests/compat run in a new container (or with exec, a running one).
py_run() {
  py_run_script=$1
  shift
  $D run --rm -i "$@" "$PY" python3 - <"$H/$py_run_script"
}

NAMES=
# A name the section uses: one left by an interrupted run goes first.
named() {
  $D rm -f "$1" >/dev/null 2>&1
  NAMES="$NAMES $1"
}
cleanup() {
  if [ "${MIRROR_STOPPED:-}" = 1 ]; then
    mirror_docker start ctrs-test-mirror >/dev/null || printf 'could not restart test mirror\n' >&2
    MIRROR_STOPPED=
  fi
  for n in $NAMES; do $D rm -f "$n" >/dev/null 2>&1; done
  NAMES=
}
trap cleanup EXIT
trap 'trap - INT; cleanup; kill -s INT $$' INT
trap 'trap - TERM; cleanup; kill -s TERM $$' TERM

setup_pull() {
  setup_image=$1
  shift
  if [ -n "${CTRS_TEST_MIRROR:-}" ]; then
    case $setup_image in
      public.ecr.aws/docker/library/*) setup_name=library/${setup_image#public.ecr.aws/docker/library/} ;;
      */*) setup_name=$setup_image ;;
      *) setup_name=library/$setup_image ;;
    esac
    setup_ref=$CTRS_TEST_MIRROR/$setup_name
    pull_retry $D pull -q "$@" "$setup_ref" >/dev/null || return 1
    $D tag "$setup_ref" "$setup_image" || return 1
    $D rmi "$setup_ref" >/dev/null || return 1
  else
    pull_retry $D pull -q "$@" "$setup_image" >/dev/null || return 1
  fi
}

for image in "$I" "$PY"; do
  if [ -n "${CTRS_TEST_MIRROR:-}" ]; then
    setup_pull "$image" || exit 1
  else
    $D image inspect "$image" >/dev/null 2>&1 || setup_pull "$image" || exit 1
  fi
done

if want resources; then
  section "resources"
  eq ncpu-is-containers-cpus "$NCPU" $D run --rm "$I" nproc
  eq cpuset-cpus "Cpus_allowed_list:${TAB}1,3|1,3" $D run --rm --cpuset-cpus 1,3 "$I" sh -c 'grep Cpus_allowed_list /proc/self/status; cat /sys/fs/cgroup/cpuset.cpus'
  eq cpuset-cpus-range "0-1" $D run --rm --cpuset-cpus 0-1 "$I" cat /sys/fs/cgroup/cpuset.cpus.effective
  fails cpuset-cpus-unavailable "Requested CPUs are not available - requested 0-63, available: 0-$((NCPU - 1))" $D run --rm --cpuset-cpus 0-63 "$I" true
  fails cpuset-cpus-syntax "Invalid value abc for cpuset cpus" $D run --rm --cpuset-cpus abc "$I" true
  eq cpuset-mems "Mems_allowed_list:${TAB}0|0" $D run --rm --cpuset-mems 0 "$I" sh -c 'grep Mems_allowed_list /proc/self/status; cat /sys/fs/cgroup/cpuset.mems'
  fails cpuset-mems-unavailable "cpuset.mems" $D run --rm --cpuset-mems 1 "$I" true
  eq memory-reservation "67108864|max" $D run --rm --memory-reservation 64m "$I" cat /sys/fs/cgroup/memory.low /sys/fs/cgroup/memory.max
  fails memory-reservation-min "Minimum memory reservation allowed is 6MB" $D run --rm --memory-reservation 1m "$I" true
  fails memory-reservation-above-limit "Minimum memory limit can not be less than memory reservation limit, see usage" $D run --rm -m 32m --memory-reservation 64m "$I" true
  fails memory-min "Minimum memory limit allowed is 6MB" $D run --rm -m 1m "$I" true
  eq memory-swap-default "67108864|67108864" $D run --rm -m 64m "$I" cat /sys/fs/cgroup/memory.max /sys/fs/cgroup/memory.swap.max
  eq memory-swap "67108864|67108864" $D run --rm -m 64m --memory-swap 128m "$I" cat /sys/fs/cgroup/memory.max /sys/fs/cgroup/memory.swap.max
  eq memory-swap-unlimited "max" $D run --rm -m 64m --memory-swap -1 "$I" cat /sys/fs/cgroup/memory.swap.max
  eq memory-swap-none "0" $D run --rm -m 64m --memory-swap 64m "$I" cat /sys/fs/cgroup/memory.swap.max
  fails memory-swap-below-limit "Minimum memoryswap limit should be larger than memory limit, see usage" $D run --rm -m 64m --memory-swap 32m "$I" true
  fails memory-swap-without-limit "You should always set the Memory limit when using Memoryswap limit, see usage" $D run --rm --memory-swap 64m "$I" true
  named cs-swap
  $D create --name cs-swap -m 64m "$I" true >/dev/null
  eq memory-swap-inspect "67108864 134217728" $D inspect -f '{{.HostConfig.Memory}} {{.HostConfig.MemorySwap}}' cs-swap
  has memory-swappiness-discarded "WARNING: Your kernel does not support memory swappiness capabilities or the cgroup is not mounted. Memory swappiness discarded." $D run --rm --memory-swappiness 10 "$I" true
  has oom-kill-disable-discarded "WARNING: Your kernel does not support OomKillDisable. OomKillDisable discarded." $D run --rm -m 64m --oom-kill-disable "$I" true
  eq oom-score-adj "500" $D run --rm --oom-score-adj 500 "$I" cat /proc/self/oom_score_adj
  eq oom-score-adj-negative "-500" $D run --rm --oom-score-adj -500 "$I" cat /proc/self/oom_score_adj
  named cs-oom
  $D run -d --name cs-oom --oom-score-adj 300 "$I" sleep 60 >/dev/null
  eq oom-score-adj-exec "300" $D exec cs-oom cat /proc/self/oom_score_adj
  fails oom-score-adj-range "Invalid value 1001, range for oom score adj is [-1000, 1000]" $D run --rm --oom-score-adj 1001 "$I" true
  fails cpu-rt-runtime "kernel does not support CPU real-time scheduler" $D run --rm --cpu-rt-runtime 950000 "$I" true
  fails cpu-rt-period "kernel does not support CPU real-time scheduler" $D run --rm --cpu-rt-period 1000000 "$I" true
  # runc writes a blkio weight to io.weight (iocost), scaled from 10-1000
  # to 1-10000, when the kernel has no BFQ io.bfq.weight, and only BFQ takes
  # per-device weights. Device limits go to io.max and slow the device.
  vda=$($D run --rm "$I" cat /sys/block/$(basename "$DISK")/dev)
  if [ "$have_io_weight" = 1 ]; then
    # iocost's io.weight takes the weight scaled to 1-10000; BFQ's io.bfq.weight takes it as given,
    # and per-device weights as well.
    if [ "$io_weight_file" = io.bfq.weight ]; then
      want_weight="default 300"
      want_device_weight="default 100|$vda 200"
    else
      want_weight="default 2930"
      want_device_weight="default 100"
    fi
    eq blkio-weight "$want_weight" $D run --rm --blkio-weight 300 "$I" cat /sys/fs/cgroup/$io_weight_file
    fails blkio-weight-range "Range of blkio weight is from 10 to 1000" $D run --rm --blkio-weight 5 "$I" true
    eq blkio-weight-device-needs-bfq "$want_device_weight" $D run --rm --blkio-weight-device "$DISK":200 "$I" cat /sys/fs/cgroup/$io_weight_file
  else
    skip blkio-weight "the host kernel has no io controller: no /sys/fs/cgroup/io.weight"
    skip blkio-weight-range "the host kernel has no io controller: no /sys/fs/cgroup/io.weight"
    skip blkio-weight-device-needs-bfq "the host kernel has no io controller: no /sys/fs/cgroup/io.weight"
  fi
  eq device-read-bps "$vda rbps=1048576 wbps=max riops=max wiops=max" $D run --rm --device-read-bps "$DISK":1mb "$I" cat /sys/fs/cgroup/io.max
  eq device-read-bps-slows-reads "slowed" $D run --rm --device "$DISK":"$DISK":r --device-read-bps "$DISK":1mb "$I" \
    sh -c "s=\$(date +%s); dd if=$DISK of=/dev/null bs=64k count=48 iflag=direct 2>/dev/null; [ \$((\$(date +%s) - s)) -ge 2 ] && echo slowed"
  eq device-write-iops "$vda rbps=max wbps=max riops=max wiops=100" $D run --rm --device-write-iops "$DISK":100 "$I" cat /sys/fs/cgroup/io.max
  eq device-write-iops-slows-writes "slowed" $D run --rm --device-write-iops "$DISK":100 "$I" \
    sh -c 's=$(date +%s); dd if=/dev/zero of=/f bs=4k count=300 oflag=direct 2>/dev/null; [ $(($(date +%s) - s)) -ge 2 ] && echo slowed'
  eq device-limits-unlimited "unlimited" $D run --rm --device "$DISK":"$DISK":r "$I" \
    sh -c "s=\$(date +%s); dd if=$DISK of=/dev/null bs=64k count=48 iflag=direct 2>/dev/null; [ \$((\$(date +%s) - s)) -lt 2 ] && echo unlimited"
  fails device-read-bps-missing "stat /dev/nosuch: no such file or directory" $D run --rm --device-read-bps /dev/nosuch:1mb "$I" true
  weights=
  for s in 2 10 512 1024 4096 262143; do
    w=$($D run --rm --cpu-shares "$s" "$I" cat /sys/fs/cgroup/cpu.weight) || w=error
    weights="$weights$s:$w "
  done
  eq cpu-shares-weight "2:1 10:4 512:59 1024:100 4096:303 262143:10000 " printf '%s' "$weights"
  named cs-shares
  $D create --name cs-shares --cpu-shares 512 "$I" true >/dev/null
  eq cpu-shares-inspect "512" $D inspect -f '{{.HostConfig.CpuShares}}' cs-shares
  eq cpus "150000 100000" $D run --rm --cpus 1.5 "$I" cat /sys/fs/cgroup/cpu.max
  eq pids-limit "33" $D run --rm --pids-limit 33 "$I" cat /sys/fs/cgroup/pids.max
  eq ulimits "1234|2345|77" $D run --rm --ulimit nofile=1234:2345 --ulimit nproc=77 "$I" sh -c 'ulimit -n; ulimit -Hn; ulimit -u'
  eq ulimit-nofile-default "1048576|1048576" $D run --rm "$I" sh -c 'ulimit -n; ulimit -Hn'
  eq sysctl-net "1234" $D run --rm --sysctl net.core.somaxconn=1234 "$I" cat /proc/sys/net/core/somaxconn
  eq sysctl-ipc "123456789" $D run --rm --sysctl kernel.shmmax=123456789 "$I" cat /proc/sys/kernel/shmmax
  # A key the kernel lacks fails the start in runc's words.
  fails sysctl-missing-key "error during container init: open sysctl net.ipv4.cs_nosuch file: unsafe procfs detected: openat2 fsmount:fscontext:proc/./sys/net/ipv4/cs_nosuch: no such file or directory" $D run --rm --sysctl net.ipv4.cs_nosuch=1 "$I" true
  eq device "a:c8|opened" $D run --rm --device /dev/net/tun "$I" sh -c 'stat -c %t:%T /dev/net/tun; exec 3<>/dev/net/tun && echo opened'
  eq device-cgroup-rule "opened" $D run --rm --device-cgroup-rule 'c 10:229 rwm' "$I" sh -c 'mknod /tmp/fuse c 10 229 && exec 3<>/tmp/fuse && echo opened'
  fails device-cgroup-default-denies "Operation not permitted" $D run --rm "$I" sh -c 'mknod /tmp/fuse c 10 229; exec 3<>/tmp/fuse'
  eq shm-size "32768" $D run --rm --shm-size 32m "$I" sh -c "df -k /dev/shm | awk 'NR==2 {print \$2}'"
  eq network-disabled "1" api_run "{\"Image\":\"$I\",\"Cmd\":[\"sh\",\"-c\",\"ip -o link | wc -l\"],\"NetworkDisabled\":true}"
  fails runtime-unknown "unknown or invalid runtime name: runsc" $D run --rm --runtime runsc "$I" true
  eq runtime-runc "ok" $D run --rm --runtime runc "$I" echo ok
  fails isolation-hyperv "invalid isolation (hyperv): linux only supports 'default'" $D run --rm --isolation hyperv "$I" true
  has io-maxbandwidth "invalid option: QoS maximum bandwidth configuration is not supported on linux" api POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"IOMaximumBandwidth\":1000000}}"
  has io-maxiops "invalid option: QoS maximum IOPs configuration is not supported on linux" api POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"IOMaximumIOps\":100}}"
  named cs-cpu-percent
  has cpu-percent-discarded '"Warnings":["linux does not support CPU percent. Percent discarded."]' api POST /containers/create?name=cs-cpu-percent "{\"Image\":\"$I\",\"HostConfig\":{\"CpuPercent\":50}}"
  matches cgroup-parent "^0::/compat-parent/[0-9a-f]{64}$" $D run --rm --cgroup-parent compat-parent --cgroupns host "$I" cat /proc/self/cgroup
  cleanup
fi

if want update; then
  section "update"
  cg="for f in cpuset.cpus memory.max memory.low memory.swap.max cpu.max cpu.weight pids.max; do printf '%s ' \"\$(cat /sys/fs/cgroup/\$f)\"; done; grep Cpus_allowed_list /proc/self/status | cut -f2"
  named cs-upd
  $D run -d --name cs-upd -m 64m "$I" sleep 300 >/dev/null
  eq update-before " 67108864 0 67108864 max 100000 100 max 0-$((NCPU - 1))" $D exec cs-upd sh -c "$cg"
  $D update --cpuset-cpus 2 cs-upd >/dev/null
  eq update-cpuset "2 67108864 0 67108864 max 100000 100 max 2" $D exec cs-upd sh -c "$cg"
  $D update --memory 128m --memory-swap 256m --memory-reservation 32m cs-upd >/dev/null
  eq update-memory "2 134217728 33554432 134217728 max 100000 100 max 2" $D exec cs-upd sh -c "$cg"
  $D update --cpu-shares 2048 --cpus 0.5 --pids-limit 50 cs-upd >/dev/null
  eq update-cpu "2 134217728 33554432 134217728 50000 100000 174 50 2" $D exec cs-upd sh -c "$cg"
  eq update-inspect "2 134217728 33554432 268435456 2048 500000000 50" $D inspect -f '{{.HostConfig.CpusetCpus}} {{.HostConfig.Memory}} {{.HostConfig.MemoryReservation}} {{.HostConfig.MemorySwap}} {{.HostConfig.CpuShares}} {{.HostConfig.NanoCpus}} {{.HostConfig.PidsLimit}}' cs-upd
  fails update-cpuset-unavailable "Requested CPUs are not available - requested 0-63, available: 0-$((NCPU - 1))" $D update --cpuset-cpus 0-63 cs-upd
  $D update --blkio-weight 300 cs-upd >/dev/null
  if [ "$have_io_weight" = 1 ]; then
    eq update-blkio-weight "$want_weight 300" sh -c "echo \$($D exec cs-upd cat /sys/fs/cgroup/$io_weight_file) \$($D inspect -f '{{.HostConfig.BlkioWeight}}' cs-upd)"
  else
    skip update-blkio-weight "the host kernel has no io controller: no /sys/fs/cgroup/io.weight"
  fi
  $D update --cpuset-cpus 3 --memory 64m --memory-swap 128m --memory-reservation 16m cs-upd >/dev/null
  $D restart -t 0 cs-upd >/dev/null
  eq update-kept-across-restart "3 67108864 16777216 67108864" $D exec cs-upd sh -c "echo \$(cat /sys/fs/cgroup/cpuset.cpus /sys/fs/cgroup/memory.max /sys/fs/cgroup/memory.low /sys/fs/cgroup/memory.swap.max)"
  named cs-upd2
  $D run -d --name cs-upd2 "$I" sleep 300 >/dev/null
  fails update-memory-needs-swap "Memory limit should be smaller than already set memoryswap limit, update the memoryswap at the same time" $D update --memory 64m cs-upd2
  named cs-upd3
  $D create --name cs-upd3 "$I" sleep 300 >/dev/null
  $D update --cpuset-cpus 1 cs-upd3 >/dev/null
  $D start cs-upd3 >/dev/null
  eq update-before-start "1" $D exec cs-upd3 cat /sys/fs/cgroup/cpuset.cpus
  cleanup
fi

if want namespaces; then
  section "namespaces"
  named cs-a
  named cs-b
  $D run -d --name cs-a --ipc shareable "$PY" sleep 300 >/dev/null
  $D run -d --name cs-b "$I" sleep 300 >/dev/null
  a_pid=$($D exec cs-a readlink /proc/self/ns/pid)
  visible='readlink /proc/self/ns/pid; ps -o args | grep -qx "sleep 300" && echo visible'
  eq pid-container "$a_pid|visible" $D run --rm --pid container:cs-a "$I" sh -c "$visible"
  host_pid=$(host_ns pid)
  eq pid-host "$host_pid|visible" $D run --rm --pid host "$I" sh -c "$visible"
  eq pid-private "1" $D run --rm "$I" sh -c 'echo $$'
  fails pid-missing "No such container: nosuch" $D run --rm --pid container:nosuch "$I" true
  a_ipc=$($D exec cs-a readlink /proc/self/ns/ipc)
  eq ipc-container "$a_ipc" $D run --rm --ipc container:cs-a "$I" readlink /proc/self/ns/ipc
  $D exec cs-a sh -c 'echo hello-shm > /dev/shm/x'
  eq ipc-shm-file "hello-shm" $D run --rm --ipc container:cs-a "$I" cat /dev/shm/x
  eq ipc-sysv-made "made True" $D exec -i cs-a python3 - sysv-make <"$H/ipc_probe.py"
  eq ipc-sysv-shared "sysv-hello" $D run --rm -i --ipc container:cs-a "$PY" python3 - sysv-read <"$H/ipc_probe.py"
  eq ipc-sysv-private "none" $D run --rm -i "$PY" python3 - sysv-read <"$H/ipc_probe.py"
  eq ipc-mq-sent "sent 0" $D exec -i cs-a python3 - mq-send <"$H/ipc_probe.py"
  eq ipc-mq-shared "mq-hello" $D run --rm -i --ipc container:cs-a "$PY" python3 - mq-recv <"$H/ipc_probe.py"
  fails ipc-not-shareable "non-shareable IPC (hint: use IpcMode:shareable for the donor container)" $D run --rm --ipc container:cs-b "$I" true
  host_ipc=$(host_ns ipc)
  eq ipc-host "$host_ipc|shm" $D run --rm --ipc host "$I" sh -c 'readlink /proc/self/ns/ipc; test -d /dev/shm && echo shm'
  eq ipc-none "missing" $D run --rm --ipc none "$I" sh -c 'test -e /dev/shm && echo present || echo missing'
  fails ipc-invalid "invalid IPC mode: foo" $D run --rm --ipc foo "$I" true
  eq ipc-inspect "shareable|private" $D inspect -f '{{.HostConfig.IpcMode}}' cs-a cs-b
  host_uts=$(host_ns uts)
  eq uts-host "$host_uts" $D run --rm --uts host "$I" readlink /proc/self/ns/uts
  fails uts-host-hostname "conflicting options: hostname and the UTS mode" $D run --rm --uts host --hostname foo "$I" true
  host_net=$(host_ns net)
  eq net-host "$host_net" $D run --rm --network host "$I" readlink /proc/self/ns/net
  b_net=$($D exec cs-b readlink /proc/self/ns/net)
  eq net-container "$b_net" $D run --rm --network container:cs-b "$I" readlink /proc/self/ns/net
  eq net-none "lo" $D run --rm --network none "$I" sh -c "ip -o link | awk -F': ' '{print \$2}'"
  host_cg=$(host_ns cgroup)
  cgroup_options() { $D run --rm "$I" awk '$3 == "cgroup2" { print $4 }' /proc/mounts; }
  cg_options=$(cgroup_options)
  eq cgroupns-host "$host_cg" $D run --rm --cgroupns host "$I" readlink /proc/self/ns/cgroup
  matches cgroupns-host-path "^0::/.+" $D run --rm --cgroupns host "$I" cat /proc/self/cgroup
  # A cgroup2 mount in the host's cgroup namespace sets the options of the host's hierarchy, which every container sees.
  eq cgroupns-host-keeps-options "$cg_options" cgroup_options
  eq cgroupns-private "0::/" $D run --rm --cgroupns private "$I" cat /proc/self/cgroup
  eq cgroupns-inspect "private" $D inspect -f '{{.HostConfig.CgroupnsMode}}' cs-b
  host_user=$(host_ns user)
  eq userns-host "$host_user" $D run --rm --userns host "$I" readlink /proc/self/ns/user
  eq all-host-namespaces "$host_pid|$host_ipc|$host_uts|$host_net|$host_cg" $D run --rm --pid host --ipc host --uts host --network host --cgroupns host "$I" sh -c "for n in pid ipc uts net cgroup; do readlink /proc/self/ns/\$n; done"
  cleanup
fi

if want security; then
  section "security options"
  fails security-opt-unknown 'invalid --security-opt 2: "foo=bar"' $D run --rm --security-opt foo=bar "$I" true
  fails no-new-privileges-invalid 'invalid --security-opt 2: "no-new-privileges=maybe"' $D run --rm --security-opt no-new-privileges=maybe "$I" true
  eq no-new-privileges "NoNewPrivs:${TAB}1" $D run --rm --security-opt no-new-privileges "$I" grep NoNewPrivs /proc/self/status
  eq no-new-privileges-false "NoNewPrivs:${TAB}0" $D run --rm --security-opt no-new-privileges=false "$I" grep NoNewPrivs /proc/self/status
  has security-opt-no-value 'invalid --security-opt 1: \"apparmor\"' api POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"SecurityOpt\":[\"apparmor\"]}}"
  # No LSM is loaded in the guest kernel, so AppArmor and SELinux labels
  # change nothing on either engine: the process has no label to read.
  has apparmor-no-lsm "read error: Invalid argument" $D run --rm --security-opt apparmor=docker-default "$I" sh -c 'cat /proc/self/attr/current; true'
  has label-no-lsm "read error: Invalid argument" $D run --rm --security-opt label=type:svirt_lxc_net_t "$I" sh -c 'cat /proc/self/attr/current; true'
  cgmount="grep ' /sys/fs/cgroup ' /proc/self/mountinfo | cut -d' ' -f6 | cut -d, -f1"
  eq writable-cgroups "rw" $D run --rm --security-opt writable-cgroups=true "$I" sh -c "$cgmount"
  eq cgroups-read-only "ro" $D run --rm "$I" sh -c "$cgmount"
  eq systempaths-unconfined "0" $D run --rm --security-opt systempaths=unconfined "$I" sh -c "grep -cE ' /proc/(sys|kcore|keys|acpi|bus|fs|irq|sysrq-trigger|timer_list|scsi) ' /proc/self/mountinfo || true"
  eq masked-paths-default "/proc/bus ro|/proc/fs ro|/proc/interrupts rw|/proc/irq ro|/proc/keys rw|/proc/sys ro|/proc/timer_list rw|/sys/firmware ro|/sys/fs/cgroup ro" $D run --rm "$I" sh -c "awk '\$5 ~ \"^/(proc|sys)/\" {split(\$6, o, \",\"); print \$5, o[1]}' /proc/self/mountinfo | grep -E '^(/proc/(bus|fs|interrupts|irq|keys|sys|timer_list)|/sys/(firmware|fs/cgroup)) ' | sort"
  eq masked-paths-custom "0|1" api_run "{\"Image\":\"$I\",\"Cmd\":[\"sh\",\"-c\",\"cat /proc/version | wc -c; grep -cE ' /proc/[a-z_]+ ' /proc/self/mountinfo\"],\"HostConfig\":{\"MaskedPaths\":[\"/proc/version\"],\"ReadonlyPaths\":[]}}"
  eq readonly-paths-custom "Read-only file system" api_run "{\"Image\":\"$I\",\"Cmd\":[\"sh\",\"-c\",\"echo 1 2>&1 > /proc/sys/net/ipv4/ip_forward | sed 's/.*: //'\"],\"HostConfig\":{\"MaskedPaths\":[],\"ReadonlyPaths\":[\"/proc/sys\"]}}"
  named cs-mask
  $D create --name cs-mask "$I" true >/dev/null
  eq masked-paths-inspect '["/proc/acpi","/proc/asound","/proc/interrupts","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/sched_debug","/proc/scsi","/proc/timer_list","/proc/timer_stats","/sys/devices/virtual/powercap","/sys/firmware"] ["/proc/bus","/proc/fs","/proc/irq","/proc/sys","/proc/sysrq-trigger"]' $D inspect -f '{{json .HostConfig.MaskedPaths}} {{json .HostConfig.ReadonlyPaths}}' cs-mask
  eq caps-default "CapInh:${TAB}0000000000000000|CapPrm:${TAB}00000000a80425fb|CapEff:${TAB}00000000a80425fb|CapBnd:${TAB}00000000a80425fb|CapAmb:${TAB}0000000000000000" $D run --rm "$I" grep -E 'Cap(Inh|Prm|Eff|Bnd|Amb)' /proc/self/status
  eq caps-drop-all "CapEff:${TAB}0000000000000000|CapBnd:${TAB}0000000000000000" $D run --rm --cap-drop ALL "$I" grep -E 'Cap(Eff|Bnd)' /proc/self/status
  eq caps-add "CapEff:${TAB}00000000a82425fb" $D run --rm --cap-add SYS_ADMIN "$I" grep CapEff /proc/self/status
  eq caps-non-root "CapEff:${TAB}0000000000000000|CapBnd:${TAB}00000000a80425fb" $D run --rm -u 1000 "$I" grep -E 'Cap(Eff|Bnd)' /proc/self/status
  eq read-only-rootfs "Read-only file system|shm" $D run --rm --read-only "$I" sh -c 'touch /x 2>&1 | sed "s/.*: //"; touch /dev/shm/y && echo shm'
  cleanup
fi

if want seccomp; then
  section "seccomp profiles"
  deny=$H/seccomp-deny.json
  errtext='2>&1 | sed "s/.*: //"'
  eq seccomp-errno "Operation not permitted" $D run --rm --security-opt "seccomp=$deny" "$I" sh -c "touch /tmp/f; chmod 600 /tmp/f $errtext"
  eq seccomp-errno-ret "Permission denied" $D run --rm --security-opt "seccomp=$deny" "$I" sh -c "mkdir /tmp/x $errtext"
  eq seccomp-others-allowed "ok" $D run --rm --security-opt "seccomp=$deny" "$I" sh -c 'ls / >/dev/null && uname >/dev/null && cat /etc/alpine-release >/dev/null && echo ok'
  eq seccomp-args "-1/22 0/0 errno 93 ok -1/75 0/0" py_run seccomp_probe.py --security-opt "seccomp=$deny"
  eq seccomp-caps-includes "Function not implemented" $D run --rm --cap-add SYS_ADMIN --security-opt "seccomp=$deny" "$I" sh -c "hostname x $errtext"
  eq seccomp-caps-includes-absent "Operation not permitted" $D run --rm --security-opt "seccomp=$deny" "$I" sh -c "hostname x $errtext"
  eq seccomp-caps-excludes "Function not implemented" $D run --rm --security-opt "seccomp=$deny" "$I" sh -c "nice -n 1 true $errtext"
  eq seccomp-caps-excludes-absent "ok" $D run --rm --cap-add SYS_ADMIN --security-opt "seccomp=$deny" "$I" sh -c 'nice -n 1 true && echo ok'
  eq seccomp-privileged-ignores "ok" $D run --rm --privileged --security-opt "seccomp=$deny" "$I" sh -c 'uname >/dev/null && echo ok'
  fails seccomp-bad-action "SCMP_ACT_FOO is not a valid action" $D run --rm --security-opt "seccomp=$H/seccomp-bad-action.json" "$I" true
  fails seccomp-not-json "Decoding seccomp profile failed" api_run "{\"Image\":\"$I\",\"HostConfig\":{\"SecurityOpt\":[\"seccomp=/etc/profile.json\"]}}"
  prof=$(mktemp -d "$TMPDIR/compat-seccomp.XXXXXX") || exit 1
  if curl -fsSL -o "$prof/default.json" "$SECCOMP_DEFAULT_URL"; then
    eq seccomp-docker-default "ok" py_run default_profile_workload.py --security-opt "seccomp=$prof/default.json"
    sed 's/"chmod",//; s/"fchmodat",//; s/"fchmodat2",//' "$prof/default.json" >"$prof/default-no-chmod.json"
    eq seccomp-docker-default-errno "Operation not permitted|ok" $D run --rm --security-opt "seccomp=$prof/default-no-chmod.json" "$I" sh -c "touch /tmp/f; chmod 600 /tmp/f $errtext; ls / >/dev/null && echo ok"
    eq seccomp-docker-default-denies "Operation not permitted" $D run --rm --security-opt "seccomp=$prof/default.json" "$I" sh -c "unshare -m true $errtext"
  else
    skip seccomp-docker-default "cannot fetch $SECCOMP_DEFAULT_URL"
  fi
  rm -r "$prof"
fi

if want logging; then
  section "logging drivers"
  port=$(awk 'BEGIN { srand(); print 20000 + int(rand() * 20000) }')
  named cs-recv
  $D create --name cs-recv -p "127.0.0.1:$port:$port" -p "127.0.0.1:$port:$port/udp" "$PY" python3 -u /log_receiver.py "$port" >/dev/null
  $D cp "$H/log_receiver.py" cs-recv:/log_receiver.py
  $D start cs-recv >/dev/null
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    if $D logs cs-recv 2>&1 | grep -q ready; then break; fi
    sleep 0.5
  done
  got() { $D logs cs-recv 2>&1 | grep -F -- "$1"; }
  id12() { $D inspect -f '{{printf "%.12s" .Id}}' "$1"; }
  named cs-sys1
  $D run --name cs-sys1 --log-driver syslog --log-opt "syslog-address=tcp://127.0.0.1:$port" "$I" sh -c 'echo out-line; sleep 0.5; echo err-line >&2' >/dev/null 2>&1
  sleep 1
  i=$(id12 cs-sys1)
  stamp='[A-Z][a-z]{2} [ 0-9][0-9] [0-9]{2}:[0-9]{2}:[0-9]{2}'
  matches syslog-tcp "<30>$stamp $i\[[0-9]+\]: out-line.n" got out-line
  matches syslog-tcp-stderr "<27>$stamp $i\[[0-9]+\]: err-line.n" got err-line
  eq syslog-local-copy "out-line|err-line" $D logs cs-sys1
  $D run --rm --log-driver syslog --log-opt "syslog-address=udp://127.0.0.1:$port" --log-opt tag=mytag --log-opt syslog-facility=local3 "$I" echo udp-line >/dev/null 2>&1
  sleep 1
  matches syslog-udp-tag-facility "UDP b'<158>$stamp mytag\[[0-9]+\]: udp-line.n'" got udp-line
  named cs-sys3
  $D run --name cs-sys3 --log-driver syslog --log-opt "syslog-address=tcp://127.0.0.1:$port" --log-opt syslog-format=rfc5424 "$I" echo r5424-line >/dev/null 2>&1
  sleep 1
  i=$(id12 cs-sys3)
  matches syslog-rfc5424 "TCP b'<30>1 [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}(Z|[+-][0-9:]{5}) [^ ]+ $i [0-9]+ $i - r5424-line.n'" got r5424-line
  fails syslog-unreachable "failed to initialize logging driver: dial tcp 127.0.0.1:1: connect: connection refused" $D run --rm --log-driver syslog --log-opt syslog-address=tcp://127.0.0.1:1 "$I" true
  fails syslog-unknown-opt "unknown log opt 'foo' for syslog log driver" $D run --rm --log-driver syslog --log-opt foo=bar "$I" true
  fails syslog-bad-scheme "unsupported scheme: 'http'" $D run --rm --log-driver syslog --log-opt syslog-address=http://x "$I" true
  fails syslog-missing-socket "stat /nonexistent/syslog.sock: no such file or directory" $D run --rm --log-driver syslog --log-opt syslog-address=unixgram:///nonexistent/syslog.sock "$I" true
  named cs-gelf
  $D run --name cs-gelf --label lab=1 -e E=2 --log-driver gelf --log-opt "gelf-address=udp://127.0.0.1:$port" --log-opt gelf-compression-type=none --log-opt labels=lab --log-opt env=E "$I" sh -c 'echo gelf-line; echo gelf-err >&2' >/dev/null 2>&1
  sleep 1
  gelf_id=$($D inspect -f '{{.Id}}' cs-gelf)
  gelf_tag=$(printf '%.12s' "$gelf_id")
  for field in '"version":"1.1"' '"short_message":"gelf-line"' '"level":6' '"_container_name":"cs-gelf"' "\"_container_id\":\"$gelf_id\"" '"_image_name":"alpine:3.23"' '"_lab":"1"' '"_E":"2"' "\"_tag\":\"$gelf_tag\""; do
    has "gelf-udp $field" "$field" got gelf-line
  done
  has gelf-udp-stderr '"level":3' got gelf-err
  $D run --rm --log-driver gelf --log-opt "gelf-address=udp://127.0.0.1:$port" "$I" echo gelf-gzip-line >/dev/null 2>&1
  sleep 1
  has gelf-udp-gzip "UDP b'gzip:{" got gelf-gzip-line
  $D run --rm --log-driver gelf --log-opt "gelf-address=tcp://127.0.0.1:$port" "$I" echo gelf-tcp-line >/dev/null 2>&1
  sleep 1
  for field in '"version":"1.1"' '"short_message":"gelf-tcp-line"' '}\x00'"'"; do
    has "gelf-tcp $field" "$field" got gelf-tcp-line
  done
  named cs-fluent
  $D run --name cs-fluent --log-driver fluentd --log-opt "fluentd-address=127.0.0.1:$port" "$I" echo fluent-line >/dev/null 2>&1
  sleep 1
  fluent_id=$($D inspect -f '{{.Id}}' cs-fluent)
  fluent_record() { got fluent-line | python3 "$H/forward_record.py" source log container_name container_id; }
  eq fluentd-forward "$(id12 cs-fluent)|source=stdout|log=fluent-line|container_name=/cs-fluent|container_id=$fluent_id" fluent_record
  fails fluentd-unreachable "dial tcp 127.0.0.1:1: connect: connection refused" $D run --rm --log-driver fluentd --log-opt fluentd-address=127.0.0.1:1 "$I" true
  # moby's fluentd parseConfig: its option set, Go's duration, integer and
  # URL words, and fluent-logger's read timeout taken, as acks would use it.
  named cs-fluent-opts
  fluentd_create() { $D rm -f cs-fluent-opts >/dev/null 2>&1; $D create --name cs-fluent-opts --log-driver fluentd --log-opt fluentd-address=127.0.0.1:1 "$@" "$I" true >/dev/null && echo created; }
  fails fluentd-async-connect-unknown "unknown log opt 'fluentd-async-connect' for fluentd log driver" fluentd_create --log-opt fluentd-async-connect=true
  eq fluentd-read-timeout-taken created fluentd_create --log-opt fluentd-read-timeout=1s
  fails fluentd-read-timeout-negative "invalid value for fluentd-read-timeout: value must be a duration that is non-negative" fluentd_create --log-opt fluentd-read-timeout=-1s
  fails fluentd-write-timeout-unitless 'invalid value for fluentd-write-timeout: value must be a duration: time: missing unit in duration "5"' fluentd_create --log-opt fluentd-write-timeout=5
  fails fluentd-retry-wait-unitless 'Error response from daemon: time: missing unit in duration "500"' fluentd_create --log-opt fluentd-retry-wait=500
  fails fluentd-reconnect-interval-range 'invalid value for fluentd-async-reconnect-interval: value ("20m0s") must be between 100ms and 10s' fluentd_create --log-opt fluentd-async-reconnect-interval=20m
  fails fluentd-max-retries-syntax 'strconv.ParseUint: parsing "-1": invalid syntax' fluentd_create --log-opt fluentd-max-retries=-1
  fails fluentd-async-syntax 'strconv.ParseBool: parsing "maybe": invalid syntax' fluentd_create --log-opt fluentd-async=maybe
  fails fluentd-address-port 'invalid fluentd-address (h:abc): parse "tcp://h:abc": invalid port ":abc" after host' $D create --name cs-fluent-opts --log-driver fluentd --log-opt fluentd-address=h:abc "$I" true
  fails fluentd-address-path 'invalid fluentd-address (tcp://h/p): should not contain a path element' $D create --name cs-fluent-opts --log-driver fluentd --log-opt fluentd-address=tcp://h/p "$I" true
  fails journald-unavailable "journald" $D run --rm --log-driver journald "$I" true
  fails log-driver-unknown 'error looking up logging plugin nosuch: plugin "nosuch" not found' $D run --rm --log-driver nosuch "$I" true
  fails json-file-unknown-opt "unknown log opt 'foo' for json-file log driver" $D run --rm --log-opt foo=bar "$I" true
  fails local-unknown-opt "unknown log opt 'foo' for log driver local" $D run --rm --log-driver local --log-opt foo=bar "$I" true
  fails log-mode-invalid "logger: logging mode not supported: xx" $D run --rm --log-opt mode=xx "$I" true
  eq log-mode-non-blocking "nb" $D run --rm --log-opt mode=non-blocking --log-opt max-buffer-size=1m "$I" echo nb
  named cs-details
  $D run --name cs-details --label a=1 --log-opt labels=a --log-opt tag=tg "$I" echo detail-line >/dev/null
  eq log-details "a=1,tag=tg detail-line" $D logs --details cs-details
  # Docker's json-file keeps one file until max-size is set, local keeps
  # 20 MiB x 5, and a remote driver's local copy is bounded as local is,
  # whatever its cache- options say.
  logs_count_hash() { $D logs "$1" 2>/dev/null | python3 "$H/count_hash.py"; }
  big="head -c 268435456 /dev/zero | tr '\\0' y | fold -w 1000"
  named cs-big
  $D run --name cs-big "$I" sh -c "$big" >/dev/null
  eq log-json-file-keeps-everything "268703891 d622161784f63b5c70500abb144bf554698c75b3a920cc2fd975979a570c69ac" logs_count_hash cs-big
  $D rm -f cs-big >/dev/null
  named cs-big-local
  $D run --name cs-big-local --log-driver local "$I" sh -c "$big" >/dev/null
  kept=$($D logs cs-big-local 2>/dev/null | wc -c | tr -d ' ')
  eq log-local-keeps-20m-by-5 "between 64 and 128 MiB" sh -c "[ '$kept' -gt 67108864 ] && [ '$kept' -lt 134217728 ] && echo 'between 64 and 128 MiB' || echo 'kept $kept bytes'"
  $D rm -f cs-big-local >/dev/null
  named cs-cache
  $D run --name cs-cache --log-driver syslog --log-opt syslog-address=udp://127.0.0.1:9 --log-opt cache-max-size=10k --log-opt cache-max-file=2 "$I" seq 1 100000 >/dev/null 2>&1
  eq log-cache-bounds-change-nothing "100000 1" sh -c "$D logs cs-cache 2>&1 | awk 'NR == 1 { first = \$0 } END { print NR, first }'"
  fails log-max-size-negative "invalid size: '-1'" $D run --rm --log-opt max-size=-1 "$I" true
  # json-file and local check only their option names at create. The
  # logger reads the values when it starts, so a bad one fails the start
  # in the logger's words and leaves the container created; local
  # compresses its rotated files unless compress=false.
  logger_failed='500 {"message":"failed to create task for container: failed to initialize logging driver: '
  log_opts_start() {
    $D rm -f cs-logopt >/dev/null 2>&1
    $D create --name cs-logopt "$@" "$I" true >/dev/null || return 1
    log_opts_said=$(start_said cs-logopt)
    case $log_opts_said in
      204*) echo started ;;
      *) printf '%s|%s\n' "$log_opts_said" "$($D inspect -f '{{.State.Status}} {{.State.ExitCode}}' cs-logopt)" ;;
    esac
  }
  named cs-logopt
  eq log-json-compress-without-max-size "${logger_failed}compress cannot be true when max-file is less than 2 or max-size is not set\"}|created 128" log_opts_start --log-opt compress=true
  eq log-json-compress-one-file "${logger_failed}compress cannot be true when max-file is less than 2 or max-size is not set\"}|created 128" log_opts_start --log-opt max-size=1k --log-opt compress=true
  eq log-json-max-size-zero "${logger_failed}max-size must be a positive number\"}|created 128" log_opts_start --log-opt max-size=0
  eq log-json-max-size-bogus "${logger_failed}invalid size: 'bogus'\"}|created 128" log_opts_start --log-opt max-size=bogus
  eq log-json-max-file-zero "${logger_failed}max-file cannot be less than 1\"}|created 128" log_opts_start --log-opt max-file=0
  eq log-json-max-file-not-a-number "${logger_failed}strconv.Atoi: parsing \\\"x\\\": invalid syntax\"}|created 128" log_opts_start --log-opt max-file=x
  eq log-json-compress-not-a-bool "${logger_failed}strconv.ParseBool: parsing \\\"x\\\": invalid syntax\"}|created 128" log_opts_start --log-opt compress=x
  eq log-local-compressed-one-file "${logger_failed}compression cannot be enabled when max file count is 1\"}|created 128" log_opts_start --log-driver local --log-opt max-file=1
  eq log-local-uncompressed-no-files "started" log_opts_start --log-driver local --log-opt max-file=0 --log-opt compress=false
  eq log-local-max-size-zero "started" log_opts_start --log-driver local --log-opt max-size=0
  eq log-local-max-file-negative "${logger_failed}max-file must not be negative\"}|created 128" log_opts_start --log-driver local --log-opt max-file=-1 --log-opt compress=false
  eq log-local-max-size-negative "${logger_failed}invalid value for max-size: -1: invalid size: '-1'\"}|created 128" log_opts_start --log-driver local --log-opt max-size=-1
  eq log-local-max-file-not-a-number "${logger_failed}invalid value for max-file: x: strconv.Atoi: parsing \\\"x\\\": invalid syntax\"}|created 128" log_opts_start --log-driver local --log-opt max-file=x
  eq log-local-compress-not-a-bool "${logger_failed}invalid boolean value for compress: strconv.ParseBool: parsing \\\"x\\\": invalid syntax\"}|created 128" log_opts_start --log-driver local --log-opt compress=x
  # LogPath is json-file's file once its logger has started, and empty for
  # local, whose files are not an API.
  named cs-logpath
  $D create --name cs-logpath "$I" true >/dev/null
  eq log-path-before-start "[]" $D inspect -f '[{{.LogPath}}]' cs-logpath
  named cs-logpath-local
  $D run --name cs-logpath-local --log-driver local "$I" true >/dev/null
  eq log-path-local-hidden "[]" $D inspect -f '[{{.LogPath}}]' cs-logpath-local
  # With compress=true a rotated file is gzipped beside the log, as
  # LOGPATH.1.gz, LOGPATH.2.gz, and docker logs still reads it.
  named cs-log-gz
  $D run --name cs-log-gz --log-opt max-size=1k --log-opt max-file=3 --log-opt compress=true "$I" awk 'BEGIN { for (i = 1; i <= 400; i++) print "line-" i }' >/dev/null
  log_gz=$($D inspect -f '{{.LogPath}}' cs-log-gz)
  for _ in $(seq 50); do
    [ -e "$log_gz.1" ] || break
    sleep 0.1
  done
  rotated_gzipped() {
    for f in "$log_gz.1" "$log_gz.1.gz" "$log_gz.2" "$log_gz.2.gz"; do [ -e "$f" ] && printf '%s ' "${f#"$log_gz"}"; done
    python3 -c 'import gzip, sys; sys.exit(0 if b"line-" in gzip.open(sys.argv[1], "rb").read() else 1)' "$log_gz.1.gz" 2>/dev/null && printf 'readable '
    $D logs cs-log-gz | awk -F- 'NR > 1 && $2 != prev + 1 { gap = 1 } { prev = $2 } END { print (gap ? "gap" : "consecutive") " to line-" prev }'
  }
  if [ -r "$log_gz.1.gz" ]; then
    eq log-rotated-files-gzipped ".1.gz .2.gz readable consecutive to line-400" rotated_gzipped
  else
    # With the engine as root on a Linux host, its container records are
    # root's: reading the rotated file is the host's business. `docker logs`
    # itself still reads every line, which the next check covers.
    skip log-rotated-files-gzipped "the rotated log $log_gz.1.gz is not readable by $(id -un); run the suite as root on a Linux host"
  fi
  # An attached `run --rm` logs as any other container does, so `docker
  # logs` of it while it runs returns all 2,688,895 bytes of the seq.
  $D run --rm --name cs-rm-attached "$I" sh -c 'seq 1 400000; exec sleep 30' >/dev/null &
  rm_job=$!
  for _ in $(seq 100); do
    [ "$($D logs --tail 1 cs-rm-attached 2>/dev/null)" = 400000 ] && break
    sleep 0.2
  done
  eq log-run-rm-attached-keeps-everything "2688895 1" sh -c "$D logs cs-rm-attached 2>/dev/null | awk '{ n += length(\$0) + 1 } NR == 1 { first = \$0 } END { print n, first }'"
  $D rm -f cs-rm-attached >/dev/null 2>&1
  wait "$rm_job"
  # A destination that reads nothing: in Docker's default mode=blocking it
  # holds back that container's writes and loses no line, while other
  # containers and its own local copy carry on, and removing it waits until
  # the destination reads again; mode=non-blocking drops past
  # max-buffer-size instead and never waits.
  sport=$((port + 1))
  named cs-stall
  $D create --name cs-stall -p "127.0.0.1:$sport:$sport" "$PY" python3 -u /stalled_receiver.py "$sport" >/dev/null
  $D cp "$H/stalled_receiver.py" cs-stall:/stalled_receiver.py
  $D start cs-stall >/dev/null
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    if $D logs cs-stall 2>&1 | grep -q ready; then break; fi
    sleep 0.5
  done
  # flood NAME [OPTION...]: 50000 lines of 4 KB marked L:NAME: to the
  # stalled receiver, then /tmp/done.
  flood() {
    flood_name=$1
    shift
    named "cs-$flood_name"
    $D run -d --name "cs-$flood_name" --log-driver syslog --log-opt "syslog-address=tcp://127.0.0.1:$sport" "$@" "$I" \
      sh -c 'yes "L:$0:$(printf %04000d 0)" | head -n 50000; touch /tmp/done; exec sleep 600' "$flood_name" >/dev/null
  }
  progress() { $D exec "cs-$1" sh -c 'test -e /tmp/done && echo done || echo writing'; }
  received() { $D exec cs-stall cat /tmp/counts | tr ' ' '\n' | sed -n "s/^$1=//p"; }
  # settle NAME SECONDS [WANT]: waits until NAME's count is WANT, or
  # without WANT has not changed for 3 s, then prints it.
  settle() {
    settle_last=x settle_same=0
    for _ in $(seq "$2"); do
      settle_now=$(received "$1")
      [ -n "${3:-}" ] && [ "$settle_now" = "$3" ] && break
      if [ "$settle_now" = "$settle_last" ]; then settle_same=$((settle_same + 1)); else settle_same=0; fi
      [ -z "${3:-}" ] && [ "$settle_same" -ge 3 ] && break
      settle_last=$settle_now
      sleep 1
    done
    printf '%s\n' "${settle_now:-0}"
  }
  # until_done NAME SECONDS: polls NAME's progress until done.
  until_done() {
    for _ in $(seq "$2"); do
      [ "$(progress "$1")" = "done" ] && break
      sleep 1
    done
    progress "$1"
  }
  flood blk
  sleep 8
  eq log-blocking-holds-writes writing progress blk
  eq log-blocking-others-run flowing timeout 30 $D run --rm "$I" echo flowing
  timeout 30 $D run --rm --log-driver syslog --log-opt "syslog-address=tcp://127.0.0.1:$port" "$I" echo other-sink-line >/dev/null 2>&1
  sleep 1
  has log-blocking-other-sink-flows other-sink-line got other-sink-line
  matches log-blocking-local-copy-readable '^L:blk:0+$' timeout 30 $D logs --tail 1 cs-blk
  $D exec cs-stall touch /tmp/go
  eq log-blocking-resumes "done" until_done blk 120
  eq log-blocking-loses-no-line 50000 settle blk 120 50000
  $D exec cs-stall rm /tmp/go
  flood nbl --log-opt mode=non-blocking --log-opt max-buffer-size=64k
  eq log-non-blocking-never-waits "done" until_done nbl 60
  $D exec cs-stall touch /tmp/go
  nbl=$(settle nbl 30)
  eq log-non-blocking-drops dropped sh -c "[ '$nbl' -lt 50000 ] && echo dropped || echo 'kept $nbl'"
  $D exec cs-stall rm /tmp/go
  flood kil
  sleep 8
  (
    timeout 120 $D rm -f cs-kil >"$TMPDIR/cs-kil.rm" 2>&1
    echo "exit $?" >>"$TMPDIR/cs-kil.rm"
  ) &
  rm_job=$!
  sleep 20
  eq log-blocking-kill-waits-for-the-destination cs-kil $D ps -a --filter name=^cs-kil$ --format '{{.Names}}'
  eq log-blocking-others-run-during-kill flowing timeout 30 $D run --rm "$I" echo flowing
  $D exec cs-stall touch /tmp/go
  wait "$rm_job"
  eq log-blocking-kill-completes-once-read "cs-kil|exit 0" cat "$TMPDIR/cs-kil.rm"
  rm -f "$TMPDIR/cs-kil.rm"
  cleanup
fi

if want mounts; then
  section "mounts"
  matches host-root-shared "(^|\|)[0-9]+ [0-9]+ [0-9:]+ / / [^ ]+ shared:[0-9]+" host_cat mountinfo
  B=/srv/compat-$$
  propagation='grep " /m " /proc/self/mountinfo | grep -oE "(shared|master):" | tr -d "\n"; echo .'
  eq bind-rprivate "." $D run --rm -v "$B/a:/m" "$I" sh -c "$propagation"
  eq bind-rshared "shared:." $D run --rm -v "$B/a:/m:rshared" "$I" sh -c "$propagation"
  eq bind-shared "shared:." $D run --rm -v "$B/a:/m:shared" "$I" sh -c "$propagation"
  eq bind-rslave "master:." $D run --rm -v "$B/a:/m:rslave" "$I" sh -c "$propagation"
  eq bind-slave "master:." $D run --rm -v "$B/a:/m:slave" "$I" sh -c "$propagation"
  eq bind-private "." $D run --rm -v "$B/a:/m:private" "$I" sh -c "$propagation"
  eq mount-bind-propagation "master:." $D run --rm --mount "type=bind,src=$B/a,dst=/m,bind-propagation=rslave" "$I" sh -c "$propagation"
  fails bind-mode-invalid "invalid mode: wat" $D run --rm -v "$B/a:/m:wat" "$I" true
  has mount-propagation-invalid 'invalid propagation mode: wat' api POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"Mounts\":[{\"Type\":\"bind\",\"Source\":\"/srv\",\"Target\":\"/v\",\"BindOptions\":{\"Propagation\":\"wat\"}}]}}"
  named cs-m1
  named cs-m2
  named cs-m3
  $D run -d --name cs-m1 --privileged -v "$B/s:/m:rshared" "$I" sleep 300 >/dev/null
  $D run -d --name cs-m2 -v "$B/s:/m:rslave" "$I" sleep 300 >/dev/null
  $D run -d --name cs-m3 -v "$B/s:/m" "$I" sleep 300 >/dev/null
  $D exec cs-m1 sh -c 'mkdir -p /m/sub && mount -t tmpfs tmpfs /m/sub && echo from-a > /m/sub/f'
  eq propagation-to-slave "from-a" $D exec cs-m2 cat /m/sub/f
  eq propagation-to-host "from-a" host_cat "root$B/s/sub/f"
  eq propagation-private "missing" $D exec cs-m3 sh -c 'cat /m/sub/f 2>/dev/null || echo missing'
  $D exec cs-m1 umount /m/sub
  named cs-m4
  $D run -d --name cs-m4 --privileged -v "$B/r:/m:rshared" "$I" sleep 300 >/dev/null
  $D exec cs-m4 sh -c 'mkdir -p /m/sub && mount -t tmpfs tmpfs /m/sub && echo inner > /m/sub/f'

  eq bind-recursive "inner" $D run --rm -v "$B/r:/m" "$I" cat /m/sub/f
  touched='touch /m/x 2>&1 | sed "s/.*: //"; touch /m/sub/y 2>&1 | sed "s/.*: //"; echo done'
  eq bind-ro-recursive "Read-only file system|Read-only file system|done" $D run --rm -v "$B/r:/m:ro" "$I" sh -c "$touched"
  eq bind-nonrecursive "missing" $D run --rm --mount "type=bind,src=$B/r,dst=/m,bind-recursive=disabled" "$I" sh -c 'cat /m/sub/f 2>/dev/null || echo missing'
  eq bind-ro-nonrecursive "Read-only file system|done" $D run --rm --mount "type=bind,src=$B/r,dst=/m,readonly,bind-recursive=writable" "$I" sh -c "$touched"
  eq bind-ro-force-recursive "Read-only file system|Read-only file system|done" $D run --rm --mount "type=bind,src=$B/r,dst=/m,readonly,bind-recursive=readonly,bind-propagation=rprivate" "$I" sh -c "$touched"
  $D exec cs-m4 umount /m/sub
  fails bind-source-missing "bind source path does not exist: $B/nope" $D run --rm --mount "type=bind,src=$B/nope,dst=/m" "$I" true
  eq bind-create-mountpoint "d" api_run "{\"Image\":\"$I\",\"Cmd\":[\"sh\",\"-c\",\"stat -c %F /m | cut -c1\"],\"HostConfig\":{\"Mounts\":[{\"Type\":\"bind\",\"Source\":\"$B/created\",\"Target\":\"/m\",\"BindOptions\":{\"CreateMountpoint\":true}}]}}"
  has bind-options-on-volume 'BindOptions must not be specified on mount type \"volume\"' api POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"Mounts\":[{\"Type\":\"volume\",\"Source\":\"cs-v\",\"Target\":\"/v\",\"BindOptions\":{\"Propagation\":\"rshared\"}}]}}"
  has volume-options-on-bind 'VolumeOptions must not be specified on mount type \"bind\"' api POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"Mounts\":[{\"Type\":\"bind\",\"Source\":\"/srv\",\"Target\":\"/v\",\"VolumeOptions\":{\"NoCopy\":true}}]}}"
  tmpfs_shape="stat -c %a /t; df -k /t | awk 'NR==2 {print \$2}'; grep ' /t ' /proc/self/mountinfo | cut -d' ' -f6"
  eq tmpfs-mount-options "1770|1024|rw,nosuid,nodev,noexec,relatime" $D run --rm --mount type=tmpfs,dst=/t,tmpfs-size=1m,tmpfs-mode=1770 "$I" sh -c "$tmpfs_shape"
  eq tmpfs-flag-options "700|2048|rw,nosuid,nodev,relatime" $D run --rm --tmpfs /t:size=2m,mode=700,exec "$I" sh -c "$tmpfs_shape"
  has tmpfs-option-invalid 'invalid mount config for type \"tmpfs\": invalid option: nr_inodes' api POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"Mounts\":[{\"Type\":\"tmpfs\",\"Target\":\"/t\",\"TmpfsOptions\":{\"Options\":[[\"nr_inodes\",\"5\"]]}}]}}"
  eq tmpfs-option-exec "rw,nosuid,nodev,relatime" api_run "{\"Image\":\"$I\",\"Cmd\":[\"sh\",\"-c\",\"grep ' /t ' /proc/self/mountinfo | cut -d' ' -f6\"],\"HostConfig\":{\"Mounts\":[{\"Type\":\"tmpfs\",\"Target\":\"/t\",\"TmpfsOptions\":{\"Options\":[[\"exec\"]]}}]}}"
  $D volume rm -f cs-sub cs-nocopy >/dev/null 2>&1
  $D run --rm -v cs-sub:/v "$I" sh -c 'mkdir -p /v/a/b && echo deep > /v/a/b/f && echo top > /v/t && ln -s /etc /v/esc'
  eq volume-subpath "f|deep" $D run --rm --mount type=volume,src=cs-sub,dst=/m,volume-subpath=a/b "$I" sh -c 'ls /m; cat /m/f'
  fails volume-subpath-missing "cannot access path" $D run --rm --mount type=volume,src=cs-sub,dst=/m,volume-subpath=zz "$I" true
  fails volume-subpath-escape "subpath must be a relative path within the volume" $D run --rm --mount type=volume,src=cs-sub,dst=/m,volume-subpath=../x "$I" true
  eq volume-nocopy "0" $D run --rm --mount type=volume,src=cs-nocopy,dst=/etc/apk,volume-nocopy "$I" sh -c 'ls /etc/apk | wc -l'
  $D volume rm cs-nocopy >/dev/null
  eq volume-copy "5" $D run --rm --mount type=volume,src=cs-nocopy,dst=/etc/apk "$I" sh -c 'ls /etc/apk | wc -l'
  $D volume rm -f cs-sub cs-nocopy >/dev/null 2>&1
  $D run --rm -v /srv:/srv-of-host "$I" rm -rf "/srv-of-host/compat-$$"
  # A start error names a bind's source as the client gave it: runc's words
  # for a file on a directory or a directory on a file, and the daemon's
  # for a --mount source gone since the create, which it refuses before
  # the container is touched.
  M=$(mktemp -d "$TMPDIR/cs-mount-paths.XXXXXX") || exit 1
  echo f >"$M/file"
  mkdir "$M/dir" "$M/gone"
  hint='Are you trying to mount a directory onto a file (or vice-versa)? Check if the specified host path exists and is the expected type'
  bind_said() { $D run --name "$1" -v "$2" "$I" true 2>&1 | sed -n 's/^docker: Error response from daemon: failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: //p' | sed 's/dstFd=[^,]*, /dstFd=FD, /'; }
  named cs-m-file-on-dir
  eq start-file-on-dir-names-source "error mounting \"$M/file\" to rootfs at \"/etc\": mount src=$M/file, dst=/etc, dstFd=FD, flags=MS_BIND|MS_REC: not a directory: $hint" bind_said cs-m-file-on-dir "$M/file:/etc"
  named cs-m-dir-on-file
  eq start-dir-on-file-names-source "error mounting \"$M/dir\" to rootfs at \"/etc/passwd\": mount src=$M/dir, dst=/etc/passwd, dstFd=FD, flags=MS_BIND|MS_REC: not a directory: $hint" bind_said cs-m-dir-on-file "$M/dir:/etc/passwd"
  named cs-m-gone
  $D create --name cs-m-gone --mount "type=bind,src=$M/gone,dst=/x" "$I" true >/dev/null
  rmdir "$M/gone"
  gone_start() { printf '%s|' "$(start_said cs-m-gone)"; $D inspect -f '{{.State.Status}} {{.State.ExitCode}} [{{.State.Error}}]' cs-m-gone; }
  eq start-bind-source-gone "400 {\"message\":\"invalid mount config for type \\\"bind\\\": bind source path does not exist: $M/gone\"}|created 0 []" gone_start
  rm -r "$M"
  cleanup
fi

if want fields; then
  section "other fields"
  # Inspect at API 1.47 has the keys Docker's has, unset ones as Docker
  # shows them unset, and the attach flags the create request gave.
  keys_present() { keys_present_path=$1; shift; api GET "$keys_present_path" | python3 "$H/keys_present.py" "$@"; }
  named cs-fields-keys
  $D run -d --name cs-fields-keys --add-host cs-a:10.1.2.3 "$I" sleep 60 >/dev/null
  eq inspect-keys-labels-driver "AppArmorProfile|GraphDriver|MountLabel|ProcessLabel" keys_present /containers/cs-fields-keys/json . AppArmorProfile GraphDriver MountLabel ProcessLabel
  eq inspect-keys-host-unset "Cgroup|ConsoleSize|ContainerIDFile|CpuCount|CpuPercent|CpuRealtimePeriod|CpuRealtimeRuntime|DeviceRequests|IOMaximumBandwidth|IOMaximumIOps|Isolation|MemorySwappiness|OomKillDisable|Runtime|VolumeDriver" keys_present /containers/cs-fields-keys/json HostConfig Cgroup ConsoleSize ContainerIDFile CpuCount CpuPercent CpuRealtimePeriod CpuRealtimeRuntime DeviceRequests IOMaximumBandwidth IOMaximumIOps Isolation MemorySwappiness OomKillDisable Runtime VolumeDriver
  eq inspect-keys-no-empty-sysctls "" keys_present /containers/cs-fields-keys/json HostConfig Sysctls
  has inspect-graph-driver '"GraphDriver":{"Data":null,"Name":"overlayfs"}' api GET /containers/cs-fields-keys/json
  eq inspect-host-unset-values 'null null null [0,0] runc' $D inspect -f '{{json .HostConfig.CapAdd}} {{json .HostConfig.CapDrop}} {{json .HostConfig.Dns}} {{json .HostConfig.ConsoleSize}} {{.HostConfig.Runtime}}' cs-fields-keys
  eq inspect-extra-hosts '["cs-a:10.1.2.3"]' $D inspect -f '{{json .HostConfig.ExtraHosts}}' cs-fields-keys
  attach_of() { $D inspect -f '{{.Config.AttachStdin}} {{.Config.AttachStdout}} {{.Config.AttachStderr}} {{.Config.StdinOnce}}' "$1"; }
  eq inspect-attach-detached "false false false false" attach_of cs-fields-keys
  named cs-fields-attach-it
  $D create --name cs-fields-attach-it -it "$I" sh >/dev/null
  eq inspect-attach-interactive "true true true true" attach_of cs-fields-attach-it
  named cs-vsrc
  $D run -d --name cs-vsrc -v cs-vf:/data "$I" sh -c 'echo from-src > /data/f; sleep 300' >/dev/null
  sleep 1
  eq volumes-from "from-src" $D run --rm --volumes-from cs-vsrc "$I" cat /data/f
  eq volumes-from-ro "Read-only file system" $D run --rm --volumes-from cs-vsrc:ro "$I" sh -c 'touch /data/g 2>&1 | sed "s/.*: //"'
  fails volumes-from-missing "No such container: nosuch" $D run --rm --volumes-from nosuch "$I" true
  # Through the API: the CLI takes this not-found error for a missing image and pulls.
  has volume-driver-unknown 'error looking up volume plugin foo: plugin \"foo\" not found' api POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"VolumeDriver\":\"foo\",\"Binds\":[\"cs-vd:/v\"]}}"
  named cs-cp
  $D run -d --name cs-cp "$PY" sleep 300 >/dev/null
  tarball=$(mktemp "$TMPDIR/compat-archive.XXXXXX") || exit 1
  python3 "$H/abs_tar.py" >"$tarball"
  eq archive-absolute-member "200" api_archive cs-cp "$tarball" "path=/&noOverwriteDirNonDir=true"
  eq archive-absolute-member-lands "compat-secret 1" $D exec -i cs-cp python3 - /run/compat-secret/token <"$H/xattr_probe.py"
  rm "$tarball"
  eq dockerenv "755 0 regular empty file" $D run --rm "$I" stat -c '%a %s %F' /.dockerenv
  named cs-diff
  $D run --name cs-diff "$I" true >/dev/null
  eq dockerenv-not-in-diff "" sh -c "$D diff cs-diff | grep dockerenv || true"
  eq volume-driver-local "ok" $D run --rm --volume-driver local -v cs-vd:/v "$I" sh -c 'touch /v/x && echo ok'
  # Inspect shows the ports, volumes, tmpfs mounts and stop signal the
  # request and the image declared, merged as Docker merges them at create.
  named cs-decl-src
  $D run --name cs-decl-src "$I" true >/dev/null
  $D commit --change 'EXPOSE 8080 53/udp' --change 'VOLUME /imgvol' --change 'STOPSIGNAL SIGQUIT' cs-decl-src compat-declared:1 >/dev/null
  declared='{{json .HostConfig.PortBindings}} {{json .Config.ExposedPorts}} {{json .Config.Volumes}} {{json .HostConfig.Tmpfs}} {{json .Config.StopSignal}} {{.HostConfig.PublishAllPorts}}'
  named cs-decl-none
  $D create --name cs-decl-none "$I" true >/dev/null
  eq inspect-declared-none '{} null null null "" false' $D inspect -f "$declared" cs-decl-none
  named cs-decl-opts
  $D create --name cs-decl-opts -p 127.0.0.1:18391:80/tcp --expose 7000-7001 -v /c3vol --tmpfs /c3tmp:size=1m "$I" true >/dev/null
  eq inspect-declared-options '{"80/tcp":[{"HostIp":"127.0.0.1","HostPort":"18391"}]} {"7000/tcp":{},"7001/tcp":{},"80/tcp":{}} {"/c3vol":{}} {"/c3tmp":"size=1m"} "" false' $D inspect -f "$declared" cs-decl-opts
  named cs-decl-image
  $D create --name cs-decl-image compat-declared:1 true >/dev/null
  eq inspect-declared-image '{} {"53/udp":{},"8080/tcp":{}} {"/imgvol":{}} null "SIGQUIT" false' $D inspect -f "$declared" cs-decl-image
  named cs-decl-merged
  $D create --name cs-decl-merged -P --stop-signal USR1 -v /extra -p 9000 -p 9001:9001/udp --tmpfs /t compat-declared:1 true >/dev/null
  eq inspect-declared-merged '{"9000/tcp":[{"HostIp":"","HostPort":""}],"9001/udp":[{"HostIp":"","HostPort":"9001"}]} {"53/udp":{},"8080/tcp":{},"9000/tcp":{},"9001/udp":{}} {"/extra":{},"/imgvol":{}} {"/t":""} "USR1" true' $D inspect -f "$declared" cs-decl-merged
  # Config.Env is moby's merge: the container's own variables, then the
  # image's it does not set. A process gets PATH and HOSTNAME first, each
  # taking the container's value, then the rest in that order, and an
  # exec's own after those; runc adds HOME last. The API is used so the
  # client's order of -e does not matter.
  named cs-env-order
  api POST "/containers/create?name=cs-env-order" "{\"Image\":\"$I\",\"Env\":[\"B=2\",\"A=1\",\"PATH=/bin:/usr/bin\"],\"Cmd\":[\"sleep\",\"300\"]}" >/dev/null
  named cs-env-image
  api POST "/containers/create?name=cs-env-image" "{\"Image\":\"$I\",\"Env\":[\"B=2\",\"A=1\"]}" >/dev/null
  eq env-container-first '["B=2","A=1","PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]' $D inspect -f '{{json .Config.Env}}' cs-env-image
  $D start cs-env-order >/dev/null
  eq env-process-order "PATH HOSTNAME B A HOME " $D exec cs-env-order sh -c 'tr "\0" "\n" </proc/1/environ | cut -d= -f1 | tr "\n" " "'
  eq env-exec-order "PATH HOSTNAME B A C HOME " $D exec -e C=3 cs-env-order sh -c 'tr "\0" "\n" </proc/$$/environ | cut -d= -f1 | tr "\n" " "'
  cleanup
  $D rmi compat-declared:1 >/dev/null 2>&1
  $D volume rm -f cs-vf cs-vd >/dev/null 2>&1
fi

if want commit; then
  section "commit"
  for t in new cp base own merged change; do $D rmi -f "compat-commit:$t" >/dev/null 2>&1; done
  # A container that never started commits as Docker commits it: its
  # filesystem is the image's, so the image gains no layer and an empty
  # history entry, and what `docker cp` put there is kept.
  layers='{{json .RootFS.Layers}}'
  base_layers=$($D image inspect -f "$layers" "$I")
  named cs-commit-new
  $D create --name cs-commit-new "$I" sh -c 'echo from-created' >/dev/null
  eq diff-never-started "" $D diff cs-commit-new
  eq commit-never-started "from-created" sh -c "$D commit cs-commit-new compat-commit:new >/dev/null && $D run --rm compat-commit:new"
  eq commit-never-started-adds-no-layer "$base_layers" $D image inspect -f "$layers" compat-commit:new
  eq commit-never-started-history "0B" sh -c "$D history --format '{{.Size}}' compat-commit:new | head -n 1"
  named cs-commit-cp
  $D create --name cs-commit-cp "$I" cat /copied >/dev/null
  printf 'copied-in\n' >"$TMPDIR/cs-commit-copied"
  $D cp "$TMPDIR/cs-commit-copied" cs-commit-cp:/copied
  rm -f "$TMPDIR/cs-commit-copied"
  eq commit-never-started-copied "copied-in" sh -c "$D commit cs-commit-cp compat-commit:cp >/dev/null && $D run --rm compat-commit:cp"
  # The image takes the container's config: its exposed ports (`-p`
  # ones too), volumes, stop signal and labels, each merged with the
  # image's as at create; `--change` comes on top.
  committed='{{json .Config.ExposedPorts}} {{json .Config.Volumes}} {{json .Config.StopSignal}} {{json .Config.Labels}}'
  named cs-commit-src
  $D run --name cs-commit-src "$I" true >/dev/null
  $D commit --change 'EXPOSE 53/udp' --change 'VOLUME /imgvol' --change 'STOPSIGNAL SIGQUIT' --change 'LABEL from.image=1 both=image' cs-commit-src compat-commit:base >/dev/null
  named cs-commit-own
  $D run --name cs-commit-own --expose 7000 -p 8080 -v /own --stop-signal SIGUSR1 --label own=1 "$I" true >/dev/null
  $D commit cs-commit-own compat-commit:own >/dev/null
  eq commit-keeps-container-config '{"7000/tcp":{},"8080/tcp":{}} {"/own":{}} "SIGUSR1" {"own":"1"}' $D image inspect -f "$committed" compat-commit:own
  named cs-commit-merged
  $D run --name cs-commit-merged --expose 7000 -v /own --label both=container compat-commit:base true >/dev/null
  $D commit cs-commit-merged compat-commit:merged >/dev/null
  eq commit-merges-image-config '{"53/udp":{},"7000/tcp":{}} {"/imgvol":{},"/own":{}} "SIGQUIT" {"both":"container","from.image":"1"}' $D image inspect -f "$committed" compat-commit:merged
  $D commit --change 'STOPSIGNAL SIGINT' --change 'LABEL own=2' cs-commit-own compat-commit:change >/dev/null
  eq commit-change-over-container-config '{"7000/tcp":{},"8080/tcp":{}} {"/own":{}} "SIGINT" {"own":"2"}' $D image inspect -f "$committed" compat-commit:change
  # Docker's containerd store records the container's Cmd, joined by
  # spaces, as the commit's history entry; the entrypoint is left out.
  newest_history() { $D history --no-trunc --format '{{.CreatedBy}}|{{.Comment}}' "$1" | head -n 1; }
  named cs-commit-hist
  $D run --name cs-commit-hist "$I" sh -c 'echo x > /f' >/dev/null
  $D commit -m kept cs-commit-hist compat-commit:hist >/dev/null
  eq commit-history-is-the-command "sh -c echo x > /f|kept" newest_history compat-commit:hist
  named cs-commit-entry
  $D create --name cs-commit-entry --entrypoint /bin/echo "$I" hi there >/dev/null
  $D commit cs-commit-entry compat-commit:entry >/dev/null
  eq commit-history-leaves-out-the-entrypoint "hi there|" newest_history compat-commit:entry
  cleanup
  for t in new cp base own merged change hist entry; do $D rmi -f "compat-commit:$t" >/dev/null 2>&1; done
fi

if want images; then
  section "image filters"
  named cs-img
  $D run --name cs-img "$I" true >/dev/null
  $D commit -c 'LABEL compat.mark=1' cs-img compat-img:labelled >/dev/null
  $D commit cs-img compat-img:plain >/dev/null
  $D rm cs-img >/dev/null
  kept() {
    for i in compat-img:labelled compat-img:plain; do
      if $D image inspect "$i" >/dev/null 2>&1; then printf '%s ' "$i"; fi
    done
  }
  eq images-label-filter "compat-img:labelled" $D images --filter label=compat.mark=1 --format '{{.Repository}}:{{.Tag}}'
  eq images-label-filter-key "compat-img:labelled" $D images --filter label=compat.mark --format '{{.Repository}}:{{.Tag}}'
  $D image prune -a -f --filter label=compat.absent=1 >/dev/null
  eq image-prune-label-matches-nothing "compat-img:labelled compat-img:plain " kept
  $D image prune -a -f --filter label=compat.mark=1 --filter until=24h >/dev/null
  eq image-prune-until-keeps-new "compat-img:labelled compat-img:plain " kept
  $D image prune -a -f --filter label!=compat.mark --filter label=compat.absent >/dev/null
  eq image-prune-label-not "compat-img:labelled compat-img:plain " kept
  $D image prune -a -f --filter label=compat.mark=1 >/dev/null
  eq image-prune-label "compat-img:plain " kept
  $D rmi compat-img:plain >/dev/null 2>&1
  # A prune reclaims the blobs it frees: a layer another image keeps stays,
  # and is not counted.
  named cs-prune-src
  # An earlier run of this section that was interrupted leaves its image
  # behind, and the prune below is labelled for it: remove its own leftovers
  # first, so the bytes it reclaims are the ones it made.
  $D rmi compat-prune:1 >/dev/null 2>&1 || :
  $D run --name cs-prune-src "$I" sh -c 'head -c 100000 /dev/urandom > /p'
  $D commit -c 'LABEL compat.prune=yes' cs-prune-src compat-prune:1 >/dev/null
  $D rm cs-prune-src >/dev/null
  saved_blobs() {
    $D save -o "$TMPDIR/cs-saved.tar" "$1" || return 1
    saved_blobs_list=$(python3 "$H/tar_members.py" blobs <"$TMPDIR/cs-saved.tar") || return 1
    rm -f "$TMPDIR/cs-saved.tar"
    printf '%s\n' "$saved_blobs_list" | LC_ALL=C sort >"$2"
  }
  saved_blobs compat-prune:1 "$TMPDIR/cs-prune-blobs" && saved_blobs "$I" "$TMPDIR/cs-base-blobs" || exit 1
  # The blobs only the pruned image names, by size. awk, not join: Alpine's
  # busybox has no join, and a missing one read as "nothing is shared".
  unshared=$(awk 'NR == FNR { base[$1] = 1; next } !($1 in base) { s += $2 } END { print s + 0 }' "$TMPDIR/cs-base-blobs" "$TMPDIR/cs-prune-blobs")
  rm -f "$TMPDIR/cs-prune-blobs" "$TMPDIR/cs-base-blobs"
  reclaimed() { api POST "/images/prune?filters=%7B%22dangling%22%3A%5B%22false%22%5D%2C%22label%22%3A%5B%22compat.prune%3Dyes%22%5D%7D" | grep -oE '"SpaceReclaimed":[0-9]+' | cut -d: -f2; }
  eq image-prune-reclaims-only-freed-blobs "$unshared" reclaimed

  # A reference is matched as Go's path.Match matches it against the
  # name's familiar and full forms, with and without a tag, so a registry
  # port is no tag.
  $D tag "$I" localhost:5056/cs-filt/x
  $D tag "$I" localhost:5056/cs-filt/x:v2
  listed() { $D images --format '{{.Repository}}:{{.Tag}}' "$1" | sort; }
  eq images-reference-registry-port "localhost:5056/cs-filt/x:latest|localhost:5056/cs-filt/x:v2" listed localhost:5056/cs-filt/x
  eq images-reference-registry-port-glob "localhost:5056/cs-filt/x:latest|localhost:5056/cs-filt/x:v2" listed 'localhost:5056/cs-filt/*'
  eq images-reference-full-name "$I" listed "docker.io/library/$I"
  $D rmi localhost:5056/cs-filt/x localhost:5056/cs-filt/x:v2 >/dev/null

  # An image ID names every name of its image: with several it is refused
  # unless forced, after a container that uses it, and forced every name
  # goes, in containerd's order of the full names.
  named cs-rmid
  $D run --name cs-rmid "$I" true
  $D commit cs-rmid compat-rmid:1 >/dev/null
  $D rm cs-rmid >/dev/null
  $D tag compat-rmid:1 compat-rmid:2
  $D tag compat-rmid:1 compat-rmid-b:1
  rmid=$($D image inspect -f '{{.Id}}' compat-rmid:1)
  rmid_short=$(printf '%s' "${rmid#sha256:}" | cut -c1-12)
  fails rmi-id-several-names "Error response from daemon: conflict: unable to delete $rmid_short (must be forced) - image is referenced in multiple repositories" $D rmi "$rmid_short"
  named cs-rmid-user
  $D create --name cs-rmid-user compat-rmid:1 true >/dev/null
  rmid_user=$($D inspect -f '{{.Id}}' cs-rmid-user | cut -c1-12)
  fails rmi-id-several-names-stopped-container "Error response from daemon: conflict: unable to delete $rmid_short (must be forced) - image is being used by stopped container $rmid_user" $D rmi "$rmid_short"
  $D rm cs-rmid-user >/dev/null
  eq rmi-id-force-untags-every-name "Untagged: compat-rmid-b:1|Untagged: compat-rmid:1|Untagged: compat-rmid:2|Deleted: $rmid" $D rmi -f "$rmid_short"
  $D rmi -f compat-rmid:1 compat-rmid:2 compat-rmid-b:1 >/dev/null 2>&1

  # A create that names no platform warns when the image it resolves is
  # not the host's.
  if [ "$($D version --format '{{.Server.Arch}}')" = arm64 ]; then
    amd=public.ecr.aws/docker/library/busybox:1.37
    [ -z "${CTRS_TEST_MIRROR:-}" ] || amd=amd64/busybox:1.37
    $D rmi -f compat-plat:amd "$amd" >/dev/null 2>&1
    setup_pull "$amd" --platform linux/amd64 || exit 1
    $D tag "$amd" compat-plat:amd
    created_warnings() {
      created=$(api POST /containers/create "{\"Image\":\"$1\"}") || return 1
      created_id=$(printf '%s' "$created" | sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
      [ -n "$created_id" ] && api DELETE "/containers/$created_id" >/dev/null
      printf '%s' "$created" | sed -n 's/.*"Warnings":\(.*\)}$/\1/p'
    }
    eq create-platform-mismatch-warns '["The requested image'"'"'s platform (linux/amd64) does not match the detected host platform (linux/arm64/v8) and no specific platform was requested"]' created_warnings compat-plat:amd
    $D rmi -f compat-plat:amd "$amd" >/dev/null 2>&1
  else
    skip create-platform-mismatch-warns "the expected host platform is written for an arm64 engine"
  fi

  section "image names in requests"
  # A path's escapes are decoded as Go's router decodes them, and a name
  # that is no reference is refused in distribution/reference's words
  # before anything is looked up.
  image_id=$($D image inspect -f '{{.Id}}' "$I")
  inspected_id() { curl -sS --unix-socket "$SOCK" -w ' %{http_code}' "http://engine/v1.47/images/$1/json" | tr -d '\n' | sed -n 's/^{.*"Id":"\([^"]*\)".* \([0-9]*\)$/\2 \1/p'; }
  lowercase='{"message":"invalid reference format: repository name (library/Alpine) must be lowercase"}'
  eq image-path-escaped "200 $image_id" inspected_id alpine%3A3.23
  eq image-path-escaped-slash "200 $image_id" inspected_id docker.io%2Flibrary%2Falpine%3A3.23
  eq image-path-bad-escape "400 Bad Request" curl -sS --unix-socket "$SOCK" "http://engine/v1.47/images/al%2xpine/json"
  eq image-name-uppercase "400 $lowercase" said GET /images/Alpine/json
  eq image-name-invalid '400 {"message":"invalid reference format"}' said GET /images/bad%21name/json
  eq image-name-digest-length '400 {"message":"invalid checksum digest length"}' said GET "/images/alpine@sha256:$(printf 'a%.0s' $(seq 40))/json"
  eq image-rm-name-invalid "400 $lowercase" said DELETE /images/Alpine
  eq image-history-name-invalid "400 $lowercase" said GET /images/Alpine/history
  eq image-save-name-invalid "400 $lowercase" said GET "/images/get?names=$I&names=Alpine"
  eq image-create-name-invalid '400 {"message":"invalid reference format"}' said POST /containers/create '{"Image":"bad!name"}'
  eq image-tag-created "201 " said POST "/images/$I/tag?repo=compat-tagged&tag=v1"
  eq image-tag-replaces-repo-tag "201 compat-tagged:v2" sh -c "curl -sS --unix-socket '$SOCK' -o /dev/null -w '%{http_code} ' -X POST 'http://engine/v1.47/images/$I/tag?repo=compat-tagged:v1&tag=v2' && $D image inspect compat-tagged:v2 >/dev/null && echo compat-tagged:v2"
  eq image-tag-without-repo "200 " said POST "/images/$I/tag"
  eq image-tag-invalid-tag '400 {"message":"invalid tag format"}' said POST "/images/$I/tag?repo=compat-tagged&tag=b%21"
  eq image-tag-digest-repo '400 {"message":"cannot import digest reference"}' said POST "/images/$I/tag?repo=compat-tagged@sha256:$(printf 'a%.0s' $(seq 64))"
  eq image-tag-ambiguous '400 {"message":"refusing to create an ambiguous tag using digest algorithm as name"}' said POST "/images/$I/tag?repo=sha256&tag=x"
  eq image-tag-target-first "400 $(printf '%s' "$lowercase" | sed 's/Alpine/Bad/')" said POST "/images/compat-absent/tag?repo=Bad"
  eq image-tag-source-invalid "404 $lowercase" said POST "/images/Alpine/tag?repo=compat-tagged"
  eq image-pull-invalid-tag '400 {"message":"invalid tag format"}' said POST "/images/create?fromImage=$I&tag=b%21"
  eq image-pull-name-invalid "400 $lowercase" said POST "/images/create?fromImage=Alpine"
  eq image-push-invalid-tag '400 {"message":"invalid tag format"}' said POST "/images/$I/push?tag=b%21"
  $D rmi compat-tagged:v1 compat-tagged:v2 >/dev/null 2>&1
  # Any Linux architecture the index has is pulled, as Docker pulls it.
  other=public.ecr.aws/docker/library/hello-world:latest
  $D rmi -f "$other" >/dev/null 2>&1
  eq pull-other-architecture "$other" pull_retry $D pull -q --platform linux/s390x "$other"
  $D rmi -f "$other" >/dev/null 2>&1
fi

if want limits; then
  section "ulimits"
  limits="sed 1d /proc/self/limits | cut -c27-67 | tr -s ' '"
  eq ulimit-every-type "100 200 |9999 99999 |unlimited unlimited |1048576 2097152 |unlimited unlimited |123456 123456 |50 60 |1234 2345 |unlimited unlimited |unlimited unlimited |88 88 |77 77 |1000 1000 |5 6 |10 10 |5000 5000 " $D run --rm --ulimit cpu=100:200 --ulimit fsize=9999:99999 --ulimit data=-1 --ulimit stack=1048576:2097152 --ulimit core=-1 --ulimit rss=123456 --ulimit nproc=50:60 --ulimit nofile=1234:2345 --ulimit memlock=-1:-1 --ulimit locks=88 --ulimit sigpending=77 --ulimit msgqueue=1000 --ulimit nice=5:6 --ulimit rtprio=10 --ulimit rttime=5000 "$I" sh -c "$limits"
  eq ulimit-fsize-enforced "153|4096" $D run --rm --ulimit fsize=4096 "$I" sh -c 'exec 2>/dev/null; head -c 8192 /dev/zero > /tmp/f; echo $?; wc -c < /tmp/f'
  host_limits=$(host_cat limits | sed 1d | grep -v 'Max open files')
  eq ulimit-defaults-inherited "$(printf '%s' "$host_limits" | tr '\n' '|')" $D run --rm "$I" sh -c "sed 1d /proc/self/limits | grep -v 'Max open files'"
  named cs-ulimit
  $D run -d --name cs-ulimit --ulimit nofile=1234:2345 --ulimit nproc=77 "$I" sleep 300 >/dev/null
  if [ "$LINUX_HOST" = 1 ]; then
    # RLIMIT_NPROC counts the processes of one uid across the whole machine,
    # and on a Linux host that uid is the host's own: root already runs more
    # than 77 of them, so an exec under that limit cannot start. Docker on
    # such a host counts the same way; the VM's root is the VM's alone.
    skip ulimit-exec "the host's uid 0 already runs more processes than the nproc limit"
  else
    eq ulimit-exec "1234|2345|77|1234|2345|77" sh -c "$D exec cs-ulimit sh -c 'ulimit -n; ulimit -Hn; ulimit -u'; $D exec -u 1000 cs-ulimit sh -c 'ulimit -n; ulimit -Hn; ulimit -u'"
  fi
  eq ulimit-inspect '[{"Name":"nofile","Hard":2345,"Soft":1234},{"Name":"nproc","Hard":77,"Soft":77}]' $D inspect -f '{{json .HostConfig.Ulimits}}' cs-ulimit
  named cs-ulimit-none
  $D create --name cs-ulimit-none "$I" true >/dev/null
  eq ulimit-inspect-none "null" $D inspect -f '{{json .HostConfig.Ulimits}}' cs-ulimit-none
  fails ulimit-above-kernel-max "error setting rlimit type 7: operation not permitted" $D run --rm --ulimit nofile=2000000:2000000 "$I" true
  named cs-ulimit-refused
  eq ulimit-refused-status "125" sh -c "$D run -d --name cs-ulimit-refused --ulimit nofile=2000000:2000000 $I true >/dev/null 2>&1; echo \$?"
  cleanup
fi

if want devices; then
  section "devices and groups"
  tun_mode=$($D run --rm --privileged "$I" sh -c 'stat -c %a /dev/net/tun 2>/dev/null || echo 600')
  eq device-renamed "a:c8 $tun_mode|absent" $D run --rm --device /dev/net/tun:/dev/mytun "$I" sh -c 'stat -c "%t:%T %a" /dev/mytun; test -e /dev/net/tun && echo present || echo absent'
  eq device-read-only "a:e5|read|Operation not permitted" $D run --rm --device /dev/fuse:/dev/myfuse:r "$I" sh -c 'stat -c "%t:%T" /dev/myfuse; (exec 3</dev/myfuse) && echo read; (exec 3<>/dev/myfuse) 2>&1 | sed "s/.*: //"'
  eq device-directory "tun" $D run --rm --device /dev/net "$I" ls /dev/net
  fails device-missing 'error gathering device information while adding custom device "/dev/nosuch": no such file or directory' $D run --rm --device /dev/nosuch "$I" true
  named cs-dev
  $D run -d --name cs-dev --device /dev/fuse:/dev/myfuse:rw --device-cgroup-rule 'c 10:200 r' "$I" sleep 300 >/dev/null
  eq device-exec "opened" $D exec cs-dev sh -c 'exec 3<>/dev/myfuse && echo opened'
  eq device-inspect '[{"PathOnHost":"/dev/fuse","PathInContainer":"/dev/myfuse","CgroupPermissions":"rw"}] ["c 10:200 r"]' $D inspect -f '{{json .HostConfig.Devices}} {{json .HostConfig.DeviceCgroupRules}}' cs-dev
  named cs-dev-none
  $D create --name cs-dev-none "$I" true >/dev/null
  eq device-inspect-none '[] null null' $D inspect -f '{{json .HostConfig.Devices}} {{json .HostConfig.DeviceCgroupRules}} {{json .HostConfig.GroupAdd}}' cs-dev-none
  eq group-add-root "Groups:${TAB}0 0 1 2 3 4 6 10 11 18 20 26 27 1234 " $D run --rm --group-add 1234 --group-add audio "$I" grep Groups /proc/self/status
  eq group-add-user "uid=65534(nobody) gid=65534(nobody) groups=1234,65534(nobody)" $D run --rm -u nobody --group-add 1234 "$I" id
  eq group-add-numeric-user "uid=1000 gid=0(root) groups=0(root),1234" $D run --rm -u 1000 --group-add 1234 "$I" id
  eq group-add-user-and-group "uid=1000 gid=1000 groups=1000,1234" $D run --rm -u 1000:1000 --group-add 1234 "$I" id
  eq user-numeric-primary-group "uid=1000 gid=0(root) groups=0(root)" $D run --rm -u 1000 "$I" id
  eq group-add-grants-access "root:*::0:::::|Permission denied" sh -c "$D run --rm -u 1000 --group-add shadow $I head -1 /etc/shadow; $D run --rm -u 1000 $I sh -c 'head -1 /etc/shadow 2>&1 | sed \"s/.*: //\"'"
  named cs-groups
  $D run -d --name cs-groups --group-add 1234 "$I" sleep 300 >/dev/null
  eq group-add-exec "uid=1000 gid=0(root) groups=0(root),1234|uid=1000 gid=1000 groups=1000,1234" sh -c "$D exec -u 1000 cs-groups id; $D exec -u 1000:1000 cs-groups id"
  eq group-add-inspect '["1234"]' $D inspect -f '{{json .HostConfig.GroupAdd}}' cs-groups
  fails group-add-missing "Unable to find group nosuchgroup: no matching entries in group file" $D run --rm --group-add nosuchgroup "$I" true
  eq group-add-missing-status "125" sh -c "$D run --rm --group-add nosuchgroup $I true >/dev/null 2>&1; echo \$?"
  cleanup
fi

if want init; then
  section "init"
  eq init-pid1 'docker-init|/sbin/docker-init -- sh -c cat /proc/1/comm; tr "\0" " " </proc/1/cmdline ' $D run --rm --init "$I" sh -c 'cat /proc/1/comm; tr "\0" " " </proc/1/cmdline'
  eq init-binary "/sbin/docker-init|executable" $D run --rm --init "$I" sh -c 'readlink /proc/1/exe; test -x /sbin/docker-init && echo executable'
  eq init-program-own-group "parent 1, own group" $D run --rm --init "$I" sh -c "set -- \$(cat /proc/\$\$/stat); [ \"\$4\" = 1 ] && [ \"\$5\" = \"\$\$\" ] && echo 'parent 1, own group'"
  eq init-user "1000|1000" $D run --rm --init -u 1000 "$I" sh -c 'grep ^Uid /proc/1/status | cut -f2; id -u'
  eq init-exit-code "3" sh -c "$D run --rm --init $I sh -c 'exit 3'; echo \$?"
  eq init-killed-status "137" sh -c "$D run --rm --init $I sh -c 'kill -KILL \$\$'; echo \$?"
  eq init-missing-binary "127" sh -c "$D run --rm --init $I no-such-binary >/dev/null 2>&1; echo \$?"
  eq init-reaps-orphans "0" $D run --rm --init "$I" sh -c '(sleep 0.2 &); sleep 1; ps -o stat | grep -c "^Z" || true'
  named cs-init-term
  named cs-noinit-term
  $D run -d --name cs-init-term --init "$I" sleep 300 >/dev/null
  $D run -d --name cs-noinit-term "$I" sleep 300 >/dev/null
  started=$(date +%s)
  $D stop -t 20 cs-init-term >/dev/null
  took=$(($(date +%s) - started))
  eq init-stop-forwards-sigterm "143 within 10 s" sh -c "echo \$($D inspect -f '{{.State.ExitCode}}' cs-init-term) \$([ $took -lt 10 ] && echo within 10 s || echo after $took s)"
  $D stop -t 2 cs-noinit-term >/dev/null
  eq no-init-ignores-sigterm "137" $D inspect -f '{{.State.ExitCode}}' cs-noinit-term
  named cs-init-usr1
  $D run -d --name cs-init-usr1 --init "$I" sh -c 'trap "echo got-usr1; exit 0" USR1; while :; do sleep 0.1; done' >/dev/null
  sleep 1
  $D kill -s USR1 cs-init-usr1 >/dev/null
  $D wait cs-init-usr1 >/dev/null
  eq init-forwards-signal "got-usr1 0" sh -c "echo \$($D logs cs-init-usr1) \$($D inspect -f '{{.State.ExitCode}}' cs-init-usr1)"
  eq init-inspect "true" $D inspect -f '{{.HostConfig.Init}}' cs-init-usr1
  eq init-mountpoint-in-diff "C /sbin|A /sbin/docker-init" sh -c "$D diff cs-init-usr1 | grep sbin"
  cleanup
fi

if want stop; then
  section "stop"
  # Each container says ready once its traps are set, and which signal
  # ended it.
  traps='trap "echo usr1; exit 42" USR1; trap "echo term; exit 43" TERM; echo ready; while :; do sleep 0.1; done'
  ready() {
    ready_tries=0
    while [ "$ready_tries" -lt 100 ]; do
      [ "$($D logs "$1" 2>&1 | grep -c ready)" -ge "${2:-1}" ] && return 0
      ready_tries=$((ready_tries + 1))
      sleep 0.1
    done
    return 1
  }
  ended() { echo "$($D logs "$1" 2>&1 | grep -v ready | tr '\n' ' ')$($D inspect -f '{{.State.ExitCode}}' "$1")"; }
  kills() { $D events --since "$2" --until "$(($(date +%s) + 1))" --filter "container=$1" --filter event=kill --format '{{.Actor.Attributes.signal}}'; }
  named cs-stop-flag
  $D run -d --name cs-stop-flag "$I" sh -c "$traps" >/dev/null
  ready cs-stop-flag
  since=$(($(date +%s) - 1))
  $D stop -s SIGUSR1 -t 5 cs-stop-flag >/dev/null
  eq stop-signal-flag "usr1 42" ended cs-stop-flag
  eq stop-signal-flag-event "10" kills cs-stop-flag "$since"
  named cs-stop-own
  $D run -d --name cs-stop-own --stop-signal USR1 "$I" sh -c "$traps" >/dev/null
  ready cs-stop-own
  $D stop -t 5 cs-stop-own >/dev/null
  eq stop-signal-create "usr1 42" ended cs-stop-own
  $D start cs-stop-own >/dev/null
  ready cs-stop-own 2
  $D stop -s TERM -t 5 cs-stop-own >/dev/null
  eq stop-signal-flag-over-create "usr1 term 43" ended cs-stop-own
  named cs-stop-img
  $D run --name cs-stop-img "$I" true >/dev/null
  $D commit --change 'STOPSIGNAL SIGUSR1' cs-stop-img compat-stopsig:1 >/dev/null
  named cs-stop-image
  $D run -d --name cs-stop-image compat-stopsig:1 sh -c "$traps" >/dev/null
  ready cs-stop-image
  $D stop -t 5 cs-stop-image >/dev/null
  eq stop-signal-image "usr1 42" ended cs-stop-image
  named cs-restart-flag
  $D run -d --name cs-restart-flag --stop-signal USR1 "$I" sh -c "$traps" >/dev/null
  ready cs-restart-flag
  $D restart -s TERM -t 5 cs-restart-flag >/dev/null
  ready cs-restart-flag 2
  eq restart-signal-flag "term true" sh -c "echo \$($D logs cs-restart-flag 2>&1 | grep -v ready) \$($D inspect -f '{{.State.Running}}' cs-restart-flag)"
  named cs-stop-timeout
  $D run -d --name cs-stop-timeout "$I" sh -c 'trap "" TERM; echo ready; while :; do sleep 0.1; done' >/dev/null
  ready cs-stop-timeout
  since=$(($(date +%s) - 1))
  $D stop -t 1 cs-stop-timeout >/dev/null
  eq stop-timeout-events "15|9" kills cs-stop-timeout "$since"
  named cs-stop-bad
  $D run -d --name cs-stop-bad "$I" sleep 300 >/dev/null
  fails stop-signal-invalid "Error response from daemon: cannot stop container: cs-stop-bad: invalid signal: SIGBOGUS" $D stop -s SIGBOGUS cs-stop-bad
  fails restart-signal-invalid "Error response from daemon: Cannot restart container cs-stop-bad: invalid signal: SIGBOGUS" $D restart -s SIGBOGUS cs-stop-bad
  eq stop-signal-invalid-keeps-running "true" $D inspect -f '{{.State.Running}}' cs-stop-bad
  $D stop -t 1 cs-stop-bad >/dev/null
  eq stop-signal-invalid-when-stopped "cs-stop-bad" $D stop -s SIGBOGUS cs-stop-bad
  fails stop-signal-create-invalid "Error response from daemon: invalid signal: BOGUS" $D create --stop-signal BOGUS "$I" true
  fails kill-signal-invalid "invalid signal: BOGUS" $D kill -s BOGUS cs-stop-flag
  cleanup
  $D rmi compat-stopsig:1 >/dev/null 2>&1
fi

if want state; then
  section "container state"
  # A container that starts again, by `docker start` or by its restart
  # policy, has ExitCode 0 until it exits again, as on Docker.
  once='[ -e /ran ] && exec sleep 300; touch /ran; exit 3'
  shown='{{.State.Status}} {{.State.ExitCode}} {{.RestartCount}}'
  named cs-state-start
  $D run --name cs-state-start "$I" sh -c "$once" >/dev/null
  eq exit-code-after-exit "exited 3 0" $D inspect -f "$shown" cs-state-start
  $D start cs-state-start >/dev/null
  eq exit-code-reset-by-start "running 0 0" $D inspect -f "$shown" cs-state-start
  named cs-state-policy
  $D run -d --name cs-state-policy --restart on-failure "$I" sh -c "$once" >/dev/null
  for _ in $(seq 100); do
    [ "$($D inspect -f "$shown" cs-state-policy)" = "running 0 1" ] && break
    [ "$($D inspect -f '{{.State.Status}} {{.RestartCount}}' cs-state-policy)" = "running 1" ] && break
    sleep 0.1
  done
  eq exit-code-reset-by-restart-policy "running 0 1" $D inspect -f "$shown" cs-state-policy
  # While its restart policy waits to start it again, a container is
  # restarting: running as far as ps and rm are concerned, without a
  # process for exec, and stopped or killed at once, for good.
  restarting() {
    for _ in $(seq 200); do
      [ "$($D inspect -f '{{.State.Status}} {{ge .RestartCount '"$2"'}}' "$1")" = "restarting true" ] && return 0
      sleep 0.1
    done
    return 1
  }
  named cs-state-backoff
  $D run -d --name cs-state-backoff --restart always "$I" sh -c 'exit 3' >/dev/null
  restarting cs-state-backoff 7
  eq restarting-state "restarting true true 0 3" $D inspect -f '{{.State.Status}} {{.State.Running}} {{.State.Restarting}} {{.State.Pid}} {{.State.ExitCode}}' cs-state-backoff
  matches restarting-listed '^restarting Restarting \(3\) ' $D ps --filter name=cs-state-backoff --format '{{.State}} {{.Status}}'
  eq restarting-status-filter "cs-state-backoff" $D ps -a --filter status=restarting --filter name=cs-state-backoff --format '{{.Names}}'
  eq restarting-not-exited "" $D ps -a --filter status=exited --filter name=cs-state-backoff --format '{{.Names}}'
  fails restarting-exec-refused "is restarting, wait until the container is running" $D exec cs-state-backoff true
  fails restarting-pause-refused "is restarting, wait until the container is running" $D pause cs-state-backoff
  fails restarting-rm-refused 'cannot remove container "cs-state-backoff": container is restarting: stop the container before removing or force remove' $D rm cs-state-backoff
  eq restarting-start-changes-nothing "cs-state-backoff|restarting" sh -c "$D start cs-state-backoff && $D inspect -f '{{.State.Status}}' cs-state-backoff"
  eq restarting-rm-forced "" sh -c "$D rm -f cs-state-backoff >/dev/null && $D ps -aq --filter name=cs-state-backoff"
  for how in stop kill; do
    named "cs-state-$how"
    $D run -d --name "cs-state-$how" --restart always "$I" sh -c 'exit 3' >/dev/null
    # The restart backoff (100 ms doubling) holds it restarting for 3.2 s from its
    # sixth restart; a host too slow to stop it there gets the next, twice as long.
    want_count=6
    for _ in 1 2 3; do
      restarting "cs-state-$how" "$want_count"
      pre=$($D inspect -f '{{.State.Status}} {{.RestartCount}}' "cs-state-$how")
      [ "${pre% *}" = restarting ] && break
      want_count=$((${pre#* } + 1))
    done
    eq "restarting-$how" "restarting|exited 3 false false" sh -c "printf '%s\n' '${pre% *}' && $D $how cs-state-$how >/dev/null && $D inspect -f '{{.State.Status}} {{.State.ExitCode}} {{.State.Running}} {{.State.Restarting}}' cs-state-$how"
    count=$($D inspect -f '{{.RestartCount}}' "cs-state-$how")
    # Past the backoff the stop interrupted, so a restart it failed to call off shows.
    sleep $(((1 << (count - 1)) / 10 + 1))
    eq "restarting-$how-for-good" "exited $count" $D inspect -f '{{.State.Status}} {{.RestartCount}}' "cs-state-$how"
  done
  # A start of a running or restarting container is answered 304, as
  # moby's validateState answers it, and a paused one is refused.
  started() { curl -sS --unix-socket "$SOCK" -o /dev/null -w '%{http_code}' -X POST "http://engine/v1.47/containers/$1/start"; }
  named cs-state-up
  $D run -d --name cs-state-up "$I" sleep 300 >/dev/null
  eq start-running-not-modified 304 started cs-state-up
  named cs-state-rs
  $D run -d --name cs-state-rs --restart always "$I" sh -c 'exit 3' >/dev/null
  restarting cs-state-rs 3
  eq start-restarting-not-modified 304 started cs-state-rs
  $D pause cs-state-up >/dev/null
  eq start-paused-refused 409 started cs-state-up
  has start-paused-says-why "cannot start a paused container, try unpause instead" curl -sS --unix-socket "$SOCK" -X POST http://engine/v1.47/containers/cs-state-up/start
  $D unpause cs-state-up >/dev/null
  # kill -s calls off a restart as moby's killWithSignal does: SIGKILL
  # always, another signal only when the container has no stop signal or
  # names this one; a restarting container gets no signal either way.
  trapped='trap "exit 4" TERM USR1; while :; do sleep 0.2; done'
  policy() {
    for _ in $(seq 150); do
      [ "$($D inspect -f '{{.State.Status}} {{ge .RestartCount '"$2"'}}' "$1")" = "running true" ] && break
      sleep 0.1
    done
    $D inspect -f '{{.State.Status}} {{ge .RestartCount '"$2"'}}' "$1"
  }
  named cs-kill-other
  $D run -d --name cs-kill-other --restart always --stop-signal SIGUSR1 "$I" sh -c "$trapped" >/dev/null
  $D kill -s TERM cs-kill-other >/dev/null
  eq kill-other-than-stop-signal-keeps-restart "running true" policy cs-kill-other 1
  named cs-kill-nostop
  $D run -d --name cs-kill-nostop --restart always "$I" sh -c "$trapped" >/dev/null
  $D kill -s USR1 cs-kill-nostop >/dev/null
  sleep 2
  eq kill-without-stop-signal-calls-off "exited 4 0" $D inspect -f '{{.State.Status}} {{.State.ExitCode}} {{.RestartCount}}' cs-kill-nostop
  named cs-kill-rs-other
  $D run -d --name cs-kill-rs-other --restart always --stop-signal SIGUSR1 "$I" sh -c 'exit 3' >/dev/null
  restarting cs-kill-rs-other 2
  count=$($D inspect -f '{{.RestartCount}}' cs-kill-rs-other)
  $D kill -s TERM cs-kill-rs-other >/dev/null
  eq restarting-kill-other-signal-keeps-restart "yes" sh -c 'for _ in $(seq 200); do [ "$('"$D"' inspect -f "{{.RestartCount}}" cs-kill-rs-other)" -gt "$1" ] && echo yes && exit; sleep 0.1; done; echo no' _ "$count"
  named cs-kill-rs-stop
  $D run -d --name cs-kill-rs-stop --restart always --stop-signal SIGUSR1 "$I" sh -c 'exit 3' >/dev/null
  restarting cs-kill-rs-stop 6
  $D kill -s USR1 cs-kill-rs-stop >/dev/null
  count=$($D inspect -f '{{.RestartCount}}' cs-kill-rs-stop)
  sleep 4
  eq restarting-kill-stop-signal-calls-off "exited $count" $D inspect -f '{{.State.Status}} {{.RestartCount}}' cs-kill-rs-stop
  # A start that fails leaves a container that never ran created, with no
  # times, and one that ran exited with its last run's times, either way
  # with the start's exit code and error, runc's reason after Docker's words.
  init_failed='failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: '
  failed_state='{{.State.Status}} {{.State.ExitCode}} {{.State.StartedAt}} {{.State.FinishedAt}} {{.State.Error}}'
  named cs-state-nope
  $D create --name cs-state-nope "$I" /nope >/dev/null
  nope="${init_failed}exec: \"/nope\": stat /nope: no such file or directory"
  fails start-failure-says-why "Error response from daemon: $nope" $D start cs-state-nope
  eq start-failure-first-keeps-created "created 127 0001-01-01T00:00:00Z 0001-01-01T00:00:00Z $nope" $D inspect -f "$failed_state" cs-state-nope
  eq start-failure-listed-created "Created" $D ps -a --filter name=cs-state-nope --format '{{.Status}}'
  eq start-failure-status 400 started cs-state-nope
  named cs-state-gone
  $D run --name cs-state-gone "$I" sh -c 'rm /bin/sh' >/dev/null
  ran=$($D inspect -f '{{.State.StartedAt}} {{.State.FinishedAt}}' cs-state-gone)
  gone="${init_failed}exec: \"sh\": executable file not found in \$PATH"
  fails start-failure-after-run-says-why "Error response from daemon: $gone" $D start cs-state-gone
  eq start-failure-after-run-keeps-times "exited 127 $ran $gone" $D inspect -f "$failed_state" cs-state-gone
  # moby looks the user and group up itself, before runc runs, and says so
  # in its own words, at a start and at an exec alike.
  named cs-state-nouser
  $D create --name cs-state-nouser -u cs-nosuchuser "$I" sleep 60 >/dev/null
  nouser="unable to find user cs-nosuchuser: no matching entries in passwd file"
  fails start-failure-unknown-user "Error response from daemon: $nouser" $D start cs-state-nouser
  eq start-failure-unknown-user-state "created 128 $nouser" $D inspect -f '{{.State.Status}} {{.State.ExitCode}} {{.State.Error}}' cs-state-nouser
  named cs-state-nogroup
  $D create --name cs-state-nogroup -u 0:cs-nosuchgroup "$I" true >/dev/null
  fails start-failure-unknown-group "Error response from daemon: unable to find group cs-nosuchgroup: no matching entries in group file" $D start cs-state-nogroup
  named cs-state-exec-user
  $D run -d --name cs-state-exec-user "$I" sleep 60 >/dev/null
  fails exec-unknown-user "$nouser" $D exec -u cs-nosuchuser cs-state-exec-user true
  # A start keeps the last run's FinishedAt until the container stops again.
  named cs-state-again
  $D run -d --name cs-state-again "$I" sleep 300 >/dev/null
  $D stop -t 0 cs-state-again >/dev/null
  for _ in $(seq 50); do
    [ "$($D inspect -f '{{.State.Status}}' cs-state-again)" = exited ] && break
    sleep 0.1
  done
  stopped_at=$($D inspect -f '{{.State.FinishedAt}}' cs-state-again)
  $D start cs-state-again >/dev/null
  eq start-keeps-finished-at "running $stopped_at" $D inspect -f '{{.State.Status}} {{.State.FinishedAt}}' cs-state-again
  $D restart -t 0 cs-state-again >/dev/null
  matches restart-finished-at-is-the-stop '^running 2[0-9]{3}-' $D inspect -f '{{.State.Status}} {{.State.FinishedAt}}' cs-state-again
  # Stats of a container that is not running are Docker's empty sample,
  # with its name and id, once or every second while streaming.
  named cs-state-idle
  $D create --name cs-state-idle "$I" true >/dev/null
  idle_id=$($D inspect -f '{{.Id}}' cs-state-idle)
  eq stats-not-running-named "cs-state-idle 0.00% 0B / 0B" $D stats --no-stream --format '{{.Name}} {{.CPUPerc}} {{.MemUsage}}' cs-state-idle
  idle_sample='{"name":"/cs-state-idle","id":"'"$idle_id"'","read":"0001-01-01T00:00:00Z","preread":"0001-01-01T00:00:00Z","memory_stats":{},"pids_stats":{},"num_procs":0}'
  sample_of() { python3 "$H/stats_sample.py"; }
  stats_once() { curl -sS --unix-socket "$SOCK" "http://engine/v1.47/containers/cs-state-idle/stats?stream=0" | sample_of; }
  eq stats-not-running-sample "$idle_sample" stats_once
  streamed() { curl -sSN --max-time 3 --unix-socket "$SOCK" "http://engine/v1.47/containers/cs-state-idle/stats" 2>/dev/null | sample_of | sort | uniq -c | awk '{ print ($1 >= 2 ? "2+" : $1), $2 }'; }
  eq stats-not-running-streams "2+ $idle_sample" streamed
  # A running container's sample names its OS too.
  named cs-state-busy
  $D run -d --name cs-state-busy "$I" sleep 300 >/dev/null
  os_type() { curl -sS --unix-socket "$SOCK" "http://engine/v1.47/containers/cs-state-busy/stats?stream=0" | sed -n 's/.*"os_type":"\([a-z]*\)".*/\1/p'; }
  eq stats-running-os-type linux os_type
  # Its pids figures name the cgroup's pids.max, "max" read as the largest
  # uint64, and follow an update.
  pids_stats() { curl -sS --unix-socket "$SOCK" "http://engine/v1.47/containers/$1/stats?stream=0&one-shot=1" | python3 "$H/json_get.py" value pids_stats limit; }
  eq stats-pids-limit-unlimited 18446744073709551615 pids_stats cs-state-busy
  named cs-state-pids
  $D run -d --name cs-state-pids --pids-limit 77 "$I" sleep 300 >/dev/null
  eq stats-pids-limit 77 pids_stats cs-state-pids
  $D update --pids-limit 88 cs-state-pids >/dev/null
  eq stats-pids-limit-updated 88 pids_stats cs-state-pids
  cleanup
fi

if want programs; then
  section "programs"
  # The CLI exits 126 when the error says "permission denied" or "is a
  # directory" and 127 when it says the program is not there; a program
  # found but not executable fails after the start, in its own output.
  status() { "$@" >/dev/null 2>&1; echo "exit $?"; }
  exec_out() { $D exec "$@" 2>/dev/null; echo "exit $?"; }
  exec_err() { $D exec "$@" 3>&1 >/dev/null 2>&3; echo "exit $?"; }
  oci='OCI runtime exec failed: exec failed: unable to start container process'
  hint='Are you trying to mount a directory onto a file (or vice-versa)? Check if the specified host path exists and is the expected type'
  fails run-not-executable 'exec: "/etc/hosts": permission denied' $D run --rm "$I" /etc/hosts
  eq run-not-executable-status "exit 126" status $D run --rm "$I" /etc/hosts
  fails run-directory 'exec: "/etc": is a directory: permission denied' $D run --rm "$I" /etc
  eq run-directory-status "exit 126" status $D run --rm "$I" /etc
  fails run-missing-file 'exec: "/nope": stat /nope: no such file or directory' $D run --rm "$I" /nope
  eq run-missing-file-status "exit 127" status $D run --rm "$I" /nope
  fails run-not-on-path "exec: \"nope\": executable file not found in \$PATH" $D run --rm "$I" nope
  eq run-not-on-path-status "exit 127" status $D run --rm "$I" nope
  fails run-under-a-file "exec: \"/etc/hosts/x\": stat /etc/hosts/x: not a directory: $hint" $D run --rm "$I" /etc/hosts/x
  eq run-under-a-file-status "exit 125" status $D run --rm "$I" /etc/hosts/x
  named cs-prog-src
  $D run --name cs-prog-src "$I" sh -c 'printf "#!/nonexistent\n" >/bad.sh; printf "garbage\n" >/garbage; chmod 755 /bad.sh /garbage' >/dev/null
  $D commit cs-prog-src compat-programs:1 >/dev/null
  named cs-prog-bad
  eq run-interpreter-missing "exec /bad.sh: no such file or directory|exit 255" sh -c "$D run --name cs-prog-bad compat-programs:1 /bad.sh 2>&1; echo exit \$?"
  eq run-interpreter-missing-logged "exec /bad.sh: no such file or directory" $D logs cs-prog-bad
  eq run-exec-format "exec /garbage: exec format error|exit 255" sh -c "$D run --rm compat-programs:1 /garbage 2>&1; echo exit \$?"
  named cs-prog
  $D run -d --name cs-prog compat-programs:1 sleep 300 >/dev/null
  eq exec-not-executable "$oci: exec: \"/etc/hosts\": permission denied|exit 126" exec_out cs-prog /etc/hosts
  eq exec-directory "$oci: exec: \"/etc\": is a directory: permission denied|exit 126" exec_out cs-prog /etc
  eq exec-missing-file "$oci: exec: \"/nope\": stat /nope: no such file or directory|exit 127" exec_out cs-prog /nope
  eq exec-not-on-path "$oci: exec: \"nope\": executable file not found in \$PATH|exit 127" exec_out cs-prog nope
  eq exec-not-executable-as-user "$oci: exec: \"/etc/shadow\": permission denied|exit 126" exec_out -u 1000 cs-prog /etc/shadow
  eq exec-tty-line-end "480d0a" sh -c "$D exec -t cs-prog nope | tail -c 3 | od -An -tx1 | tr -d ' \n'"
  eq exec-interpreter-missing "exec /bad.sh: no such file or directory|exit 255" exec_err cs-prog /bad.sh
  eq exec-exec-format "exec /garbage: exec format error|exit 255" exec_err cs-prog /garbage
  # A detached exec whose program cannot start fails its request, which
  # the CLI reports with exit 1; the exec keeps the exit code it would
  # have had attached.
  exec_detached() { $D exec -d "$@" 2>&1; echo "exit $?"; }
  eq exec-detached-missing-file "Error response from daemon: $oci: exec: \"/nope\": stat /nope: no such file or directory|exit 1" exec_detached cs-prog /nope
  eq exec-detached-directory "Error response from daemon: $oci: exec: \"/etc\": is a directory: permission denied|exit 1" exec_detached cs-prog /etc
  eq exec-detached-starts "exit 0" exec_detached cs-prog true
  exec_api() {
    exec_api_id=$(api POST /containers/cs-prog/exec '{"Cmd":["/nope"]}' | sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
    exec_api_status=$(curl -sS -o /dev/null -w '%{http_code}' --unix-socket "$SOCK" -X POST -H 'Content-Type: application/json' -d '{"Detach":true}' "http://engine/v1.47/exec/$exec_api_id/start")
    exec_api_json=$(api GET "/exec/$exec_api_id/json")
    exec_api_running=$(printf '%s' "$exec_api_json" | sed -n 's/.*"Running":\([a-z]*\).*/\1/p')
    exec_api_code=$(printf '%s' "$exec_api_json" | sed -n 's/.*"ExitCode":\([0-9-]*\).*/\1/p')
    echo "$exec_api_status $exec_api_running $exec_api_code"
  }
  eq exec-detached-status-and-exit-code "400 false 127" exec_api
  # An exec's working directory is runc's: never made, entered as root
  # before the user changes, and a failure is the start's.
  cwd_failed='chdir to cwd ("/nope") set in config.json failed: no such file or directory'
  eq exec-workdir-missing "$oci: $cwd_failed|exit 127" exec_out -w /nope cs-prog pwd
  eq exec-workdir-missing-tty "$oci: $cwd_failed|exit 127" exec_out -t -w /nope cs-prog pwd
  eq exec-detached-workdir-missing "Error response from daemon: $oci: $cwd_failed|exit 1" exec_detached -w /nope cs-prog pwd
  eq exec-workdir-not-made "absent" $D exec cs-prog sh -c '[ -e /nope ] && echo made || echo absent'
  eq exec-workdir-only-root-enters "/root|exit 0" exec_out -u 1000 -w /root cs-prog pwd
  eq exec-workdir-under-a-file "$oci: chdir to cwd (\"/etc/hosts\") set in config.json failed: not a directory: $hint|exit 127" exec_out -w /etc/hosts cs-prog pwd
  # A container's own working directory is entered as root first too,
  # after Docker has made a missing one as root.
  eq run-workdir-only-root-enters "/root" $D run --rm -u nobody -w /root "$I" pwd
  eq run-workdir-made-under-root-only "/root/made|755 root" $D run --rm -u 1000 -w /root/made "$I" sh -c 'pwd; stat -c "%a %U" .'
  # moby looks an exec's user and group up in the container at create,
  # before a client attaches, and refuses a name its files lack; a number
  # needs no entry.
  exec_status() { said POST /containers/cs-prog/exec "$1" | cut -d' ' -f1; }
  eq exec-unknown-user-at-create '400 {"message":"unable to find user cs-nosuchuser: no matching entries in passwd file"}' said POST /containers/cs-prog/exec '{"Cmd":["true"],"User":"cs-nosuchuser"}'
  eq exec-unknown-group-at-create '400 {"message":"unable to find group cs-nosuchgroup: no matching entries in group file"}' said POST /containers/cs-prog/exec '{"Cmd":["true"],"User":"0:cs-nosuchgroup"}'
  eq exec-numeric-user-at-create "201" exec_status '{"Cmd":["true"],"User":"4242:4242"}'
  eq exec-unknown-user-before-attach "Error response from daemon: unable to find user cs-nosuchuser: no matching entries in passwd file|exit 1" exec_err -u cs-nosuchuser cs-prog true
  # An exec's DetachKeys are read as moby/term reads them at create; ones
  # it cannot read fail the create (500), and inspect shows them encoded.
  eq exec-detach-keys-unreadable '500 {"message":"Invalid escape keys (bogus) provided"}' said POST /containers/cs-prog/exec '{"Cmd":["true"],"DetachKeys":"bogus"}'
  exec_detach_keys() {
    exec_dk_id=$(api POST /containers/cs-prog/exec "{\"Cmd\":[\"true\"],\"DetachKeys\":\"$1\"}" | sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
    api GET "/exec/$exec_dk_id/json" | python3 "$H/json_get.py" value DetachKeys
  }
  eq exec-detach-keys-inspect '"AXg="' exec_detach_keys 'ctrl-a,x'
  eq exec-detach-keys-default '""' exec_detach_keys ''
  # A working directory that is a file fails the create, in moby's words,
  # and leaves no container.
  named cs-prog-wd
  eq create-workdir-is-a-file '500 {"message":"Cannot mkdir: /etc/passwd is not a directory"}' said POST '/containers/create?name=cs-prog-wd' "{\"Image\":\"$I\",\"WorkingDir\":\"/etc/passwd\"}"
  eq create-workdir-is-a-file-leaves-nothing "" $D ps -aq --filter name=cs-prog-wd
  fails run-workdir-is-a-file "docker: Error response from daemon: Cannot mkdir: /etc/hostname is not a directory" $D run --rm -w /etc/hostname "$I" true
  matches create-workdir-under-a-file '^500 \{"message":"lstat .*/etc/hosts/x: not a directory"\}$' said POST '/containers/create?name=cs-prog-wd' "{\"Image\":\"$I\",\"WorkingDir\":\"/etc/hosts/x\"}"
  # A healthcheck whose program cannot start gets -1 and the reason.
  named cs-prog-health
  api POST "/containers/create?name=cs-prog-health" "{\"Image\":\"$I\",\"Cmd\":[\"sleep\",\"300\"],\"Healthcheck\":{\"Test\":[\"CMD\",\"/nope\"],\"Interval\":500000000,\"Retries\":1}}" >/dev/null
  $D start cs-prog-health >/dev/null
  for _ in $(seq 50); do
    [ "$($D inspect -f '{{.State.Health.Status}}' cs-prog-health)" = unhealthy ] && break
    sleep 0.2
  done
  eq health-program-cannot-start "unhealthy -1 $oci: exec: \"/nope\": stat /nope: no such file or directory" $D inspect -f '{{.State.Health.Status}} {{(index .State.Health.Log 0).ExitCode}} {{(index .State.Health.Log 0).Output}}' cs-prog-health
  cleanup
  $D rmi compat-programs:1 >/dev/null 2>&1
fi

if want volumes; then
  section "volume driver options"
  vd=$(mktemp -d "$TMPDIR/compat-voldev.XXXXXX") || exit 1
  chmod 700 "$vd"
  echo from-host >"$vd/f"
  for v in cs-vo-bind cs-vo-empty cs-vo-ro cs-vo-tmp cs-vo-nfs cs-vo-missing cs-vo-bad; do $D volume rm -f "$v" >/dev/null 2>&1; done
  $D volume create --opt type=none --opt o=bind --opt device="$vd" cs-vo-bind >/dev/null
  eq volume-bind-device-inspect "{\"device\":\"$vd\",\"o\":\"bind\",\"type\":\"none\"} local" $D volume inspect -f '{{json .Options}} {{.Driver}}' cs-vo-bind
  eq volume-bind-device-read "from-host|700" $D run --rm -v cs-vo-bind:/v "$I" sh -c 'cat /v/f; stat -c %a /v'
  $D run --rm -v cs-vo-bind:/v "$I" sh -c 'echo from-container > /v/g'
  eq volume-bind-device-write "from-container|700" sh -c "cat '$vd/g'; python3 '$H/file_mode.py' '$vd'"
  ve=$(mktemp -d "$TMPDIR/compat-voldev-empty.XXXXXX") || exit 1
  chmod 700 "$ve"
  $D volume create --opt type=none --opt o=bind --opt device="$ve" cs-vo-empty >/dev/null
  eq volume-bind-device-empty-keeps-mode "700|700" sh -c "$D run --rm -v cs-vo-empty:/v $I stat -c %a /v; python3 '$H/file_mode.py' '$ve'"
  $D volume create --opt type=none --opt o=bind,ro --opt device="$vd" cs-vo-ro >/dev/null
  eq volume-bind-device-ro "Read-only file system" $D run --rm -v cs-vo-ro:/v "$I" sh -c 'touch /v/x 2>&1 | sed "s/.*: //"'
  $D volume create --opt type=none --opt o=bind --opt device="$vd/nosuch" cs-vo-missing >/dev/null
  fails volume-bind-device-missing "flags: 0x1000: no such file or directory" $D run --rm -v cs-vo-missing:/v "$I" true
  $D volume create --opt type=tmpfs --opt device=tmpfs --opt o=size=1m,uid=1000,mode=0750 cs-vo-tmp >/dev/null
  # A host kernel's tmpfs reports inode64 too; the options the engine asked
  # for are what is checked.
  matches volume-tmpfs '^1000 750\|1024\|tmpfs tmpfs rw,size=1024k,mode=750,uid=1000(,inode64)?$' $D run --rm -v cs-vo-tmp:/v "$I" sh -c "stat -c '%u %a' /v; df -k /v | awk 'NR==2 {print \$2}'; grep ' /v ' /proc/self/mountinfo | sed 's/.* - //'"
  # The guest kernel has no NFS client, on either engine.
  $D volume create --opt type=nfs --opt o=addr=10.0.0.1,rw --opt device=:/export cs-vo-nfs >/dev/null
  if [ "$have_nfs_client" = 1 ]; then
    skip volume-nfs-no-client "the host kernel has an NFS client, so the mount is attempted (and times out) instead of failing with no such device"
  else
    fails volume-nfs-no-client "data: addr=10.0.0.1: no such device" $D run --rm -v cs-vo-nfs:/v "$I" true
  fi
  fails volume-option-unknown 'create cs-vo-bad: invalid option: "foo"' $D volume create --opt foo=bar cs-vo-bad
  fails volume-option-size "create cs-vo-bad: quota size requested but no quota support" $D volume create --opt size=1g cs-vo-bad
  fails volume-option-no-device 'create cs-vo-bad: missing required option: "device"' $D volume create --opt type=nfs cs-vo-bad
  for v in cs-vo-bind cs-vo-empty cs-vo-ro cs-vo-tmp cs-vo-nfs cs-vo-missing cs-vo-bad; do $D volume rm -f "$v" >/dev/null 2>&1; done
  rm -r "$vd" "$ve"

  section "volume records"
  # A volume shows the labels and options it was made with, null when none
  # were given; an anonymous one carries Docker's anonymous label. Cluster
  # volume options need a swarm manager, and `rm -f` forgives only a
  # missing volume, never one in use.
  vr="cs-vr-plain cs-vr-given cs-vr-empty cs-vr-implicit cs-vr-mount cs-vr-mount-opts cs-vr-nocopy cs-vr-cluster cs-vr-old-api cs-vr-used cs-vr-missing"
  for v in $vr; do $D volume rm -f "$v" >/dev/null 2>&1; done
  shown='{{json .Labels}} {{json .Options}}'
  $D volume create cs-vr-plain >/dev/null
  eq volume-labels-options-none "null null" $D volume inspect -f "$shown" cs-vr-plain
  $D volume create --label a=b --opt type=tmpfs --opt device=tmpfs cs-vr-given >/dev/null
  eq volume-labels-options-given '{"a":"b"} {"device":"tmpfs","type":"tmpfs"}' $D volume inspect -f "$shown" cs-vr-given
  api POST /volumes/create '{"Name":"cs-vr-empty","Labels":{},"DriverOpts":{}}' >/dev/null
  eq volume-labels-options-empty "{} {}" $D volume inspect -f "$shown" cs-vr-empty
  listed_volume() { api GET "/volumes?filters=%7B%22name%22%3A%5B%22$1%22%5D%7D" | grep -oE '"(Labels|Options)":[^,}]*'; }
  eq volume-list-labels-options-none '"Labels":null|"Options":null' listed_volume cs-vr-plain
  $D run --rm -v cs-vr-implicit:/v "$I" true
  eq volume-implicit-labels-options "null null" $D volume inspect -f "$shown" cs-vr-implicit
  named cs-vr-anon
  $D create --name cs-vr-anon -v /anon "$I" true >/dev/null
  anon=$($D inspect -f '{{range .Mounts}}{{.Name}}{{end}}' cs-vr-anon)
  eq volume-anonymous-label '{"com.docker.volume.anonymous":""} null' $D volume inspect -f "$shown" "$anon"
  eq volume-anonymous-label-filter "$anon" $D volume ls -q --filter label=com.docker.volume.anonymous --filter "name=$anon"
  $D run --rm --mount type=volume,src=cs-vr-mount,dst=/m,volume-label=a=b "$I" true
  eq volume-mount-labels '{"a":"b"} null' $D volume inspect -f "$shown" cs-vr-mount
  $D run --rm --mount type=volume,src=cs-vr-mount-opts,dst=/m,volume-label=a=b,volume-opt=type=tmpfs,volume-opt=device=tmpfs "$I" true
  eq volume-mount-labels-options '{"a":"b"} {"device":"tmpfs","type":"tmpfs"}' $D volume inspect -f "$shown" cs-vr-mount-opts
  $D run --rm --mount type=volume,src=cs-vr-nocopy,dst=/m,volume-nocopy "$I" true
  eq volume-mount-no-labels-options "null null" $D volume inspect -f "$shown" cs-vr-nocopy
  swarm='This node is not a swarm manager. Use "docker swarm init" or "docker swarm join" to connect this node to swarm and try again.'
  fails volume-cluster-options-refused "Error response from daemon: $swarm" $D volume create --group g cs-vr-cluster
  has volume-cluster-spec-refused '503 {"message":"This node is not a swarm manager. Use' sh -c "curl -sS --unix-socket '$SOCK' -X POST -H 'Content-Type: application/json' -d '{\"Name\":\"cs-vr-cluster\",\"ClusterVolumeSpec\":{}}' -o '$TMPDIR/cs-vr-body' -w '%{http_code} ' http://engine/v1.47/volumes/create && cat '$TMPDIR/cs-vr-body'; rm -f '$TMPDIR/cs-vr-body'"
  eq volume-cluster-not-made "" $D volume ls -q --filter name=cs-vr-cluster
  eq volume-cluster-spec-ignored-before-1.42 "201 cs-vr-old-api" sh -c "curl -sS --unix-socket '$SOCK' -X POST -H 'Content-Type: application/json' -d '{\"Name\":\"cs-vr-old-api\",\"ClusterVolumeSpec\":{}}' -o /dev/null -w '%{http_code}' http://engine/v1.41/volumes/create; printf ' '; $D volume ls -q --filter name=cs-vr-old-api"
  eq volume-rm-force-missing "cs-vr-missing" $D volume rm -f cs-vr-missing
  eq volume-rm-force-missing-api "204" curl -sS --unix-socket "$SOCK" -X DELETE -o /dev/null -w '%{http_code}' "http://engine/v1.47/volumes/cs-vr-missing?force=1"
  fails volume-rm-missing "no such volume" $D volume rm cs-vr-missing
  named cs-vr-user
  $D run -d --name cs-vr-user -v cs-vr-used:/v "$I" sleep 300 >/dev/null
  fails volume-rm-force-in-use "volume is in use" $D volume rm -f cs-vr-used
  eq volume-rm-force-in-use-kept "cs-vr-used" $D volume ls -q --filter name=cs-vr-used
  cleanup
  $D volume rm -f "$anon" >/dev/null 2>&1
  for v in $vr; do $D volume rm -f "$v" >/dev/null 2>&1; done
fi

if want logs; then
  section "logs"
  named cs-logs
  $D run --name cs-logs "$I" sh -c "for i in 1 2 3 4 5; do echo line\$i; sleep 0.2; done; echo err1 >&2" >/dev/null 2>&1
  lq() { python3 "$H/log_query.py" "$SOCK" "$@"; }
  all="line1|line2|line3|line4|line5|err1"
  stamp='[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{9}Z'
  matches logs-timestamps "^($stamp line[1-5]\|){5}$stamp err1$" $D logs -t cs-logs
  # Docker stamps to the nanosecond; a 1 us clock gives all six stamps three trailing zeros (CTRS-175).
  matches logs-timestamps-nanoseconds "\.[0-9]{6}([0-9]{2}[1-9]|[0-9][1-9]0|[1-9]00)Z" $D logs -t cs-logs
  eq logs-all "$all" $D logs cs-logs
  eq logs-tail "line5|err1" $D logs --tail 2 cs-logs
  eq logs-tail-zero "" $D logs --tail 0 cs-logs
  eq logs-tail-all "$all" $D logs --tail all cs-logs
  eq logs-tail-negative "line1 line2 line3 line4 line5 err1" lq cs-logs 'stdout=1&stderr=1&tail=-1'
  eq logs-tail-not-a-number "line1 line2 line3 line4 line5 err1" lq cs-logs 'stdout=1&stderr=1&tail=abc'
  eq logs-tail-counts-both-streams "" lq cs-logs 'stdout=1&tail=1'
  eq logs-since-at-a-line "line2 line3 line4 line5 err1" lq cs-logs 'stdout=1&stderr=1&since={t2}'
  eq logs-since-after-a-line "line3 line4 line5 err1" lq cs-logs 'stdout=1&stderr=1&since={t2+1}'
  eq logs-until-at-a-line "line1 line2" lq cs-logs 'stdout=1&stderr=1&until={t2}'
  eq logs-until-before-a-line "line1" lq cs-logs 'stdout=1&stderr=1&until={t2-1}'
  eq logs-since-until-one-line "line2" lq cs-logs 'stdout=1&stderr=1&since={t2}&until={t2}'
  eq logs-tail-before-until "" lq cs-logs 'stdout=1&stderr=1&tail=3&until={t2}'
  eq logs-tail-before-since "line4 line5 err1" lq cs-logs 'stdout=1&stderr=1&tail=3&since={t2}'
  eq logs-since-zero "line1 line2 line3 line4 line5 err1" lq cs-logs 'stdout=1&stderr=1&since=0'
  eq logs-since-negative "line1 line2 line3 line4 line5 err1" lq cs-logs 'stdout=1&stderr=1&since=-5'
  eq logs-since-invalid '400 invalid value for "since": invalid timestamp "1e5": invalid seconds "1e5": invalid syntax' lq cs-logs 'stdout=1&since=1e5'
  eq logs-until-invalid '400 invalid value for "until": invalid timestamp "abc": invalid seconds "abc": invalid syntax' lq cs-logs 'stdout=1&until=abc'
  eq logs-since-out-of-range '400 invalid value for "since": invalid timestamp "99999999999999999999": invalid seconds "99999999999999999999": value out of range' lq cs-logs 'stdout=1&since=99999999999999999999'
  eq logs-since-invalid-nanoseconds "400 invalid value for \"since\": invalid timestamp \"1.5x\": invalid nanoseconds: invalid character 'x' at position 1" lq cs-logs 'stdout=1&since=1.5x'
  t2=$(lq cs-logs stamp 2 rfc3339)
  eq logs-cli-since-rfc3339 "line2|line3|line4|line5|err1" $D logs --since "$t2" cs-logs
  eq logs-cli-until-rfc3339 "line1|line2" $D logs --until "$t2" cs-logs
  eq logs-cli-since-zone-offset "line2|line3|line4|line5|err1" $D logs --since "$(lq cs-logs stamp 2 offset)" cs-logs
  eq logs-cli-since-unix "line2|line3|line4|line5|err1" $D logs --since "$(lq cs-logs stamp 2 unix)" cs-logs
  eq logs-cli-since-duration "$all" $D logs --since 1h cs-logs
  eq logs-cli-until-duration "" $D logs --until 1h cs-logs
  eq logs-timestamps-tail "$(lq cs-logs stamp 6 rfc3339) err1" $D logs -t --tail 1 cs-logs
  named cs-logs-follow
  $D run -d --name cs-logs-follow "$I" sh -c 'echo old; sleep 2; echo new; sleep 0.5' >/dev/null
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    if $D logs cs-logs-follow 2>&1 | grep -q old; then break; fi
    sleep 0.2
  done
  eq logs-follow-tail-zero "new" $D logs -f --tail 0 cs-logs-follow
  named cs-logs-ticks
  $D run -d --name cs-logs-ticks "$I" sh -c "i=0; while [ \$i -lt 50 ]; do echo tick\$i; i=\$((i + 1)); sleep 0.2; done" >/dev/null
  sleep 0.5
  eq logs-follow-until-future "True 0|true" sh -c "python3 '$H/log_query.py' '$SOCK' cs-logs-ticks follow-until 1.5; $D inspect -f '{{.State.Running}}' cs-logs-ticks"
  cleanup
fi

if want import; then
  section "import"
  imp=$(mktemp -d "$TMPDIR/compat-import.XXXXXX") || exit 1
  ARCH=$($D version --format '{{.Server.Arch}}')
  named cs-imp-src
  $D create --name cs-imp-src "$I" >/dev/null
  $D export cs-imp-src >"$imp/rootfs.tar"
  gzip -c "$imp/rootfs.tar" >"$imp/rootfs.tar.gz"
  bzip2 -c "$imp/rootfs.tar" >"$imp/rootfs.tar.bz2"
  echo "not a tar archive" >"$imp/bad.tar"
  release=$($D run --rm "$I" cat /etc/alpine-release)
  for t in plain latest stdin gz bz2 msg changes commit amd64 armv7 url bad; do $D rmi -f "compat-import:$t" >/dev/null 2>&1; done
  # An empty file is an empty layer, named by the digest of no bytes.
  : >"$imp/empty"
  $D rmi -f compat-import:empty >/dev/null 2>&1
  eq import-empty-file '["sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"]' sh -c "$D import '$imp/empty' compat-import:empty >/dev/null && $D image inspect -f '{{json .RootFS.Layers}}' compat-import:empty"
  $D rmi -f compat-import:empty >/dev/null 2>&1
  iid=$($D import "$imp/rootfs.tar" compat-import:plain 2>&1)
  matches import-prints-id '^sha256:[0-9a-f]{64}$' printf '%s' "$iid"
  eq import-id-names-image "$iid" $D image inspect -f '{{.Id}}' compat-import:plain
  eq import-run "$release" $D run --rm compat-import:plain cat /etc/alpine-release
  eq import-defaults "$ARCH linux [Imported from -] 1" $D image inspect -f '{{.Architecture}} {{.Os}} [{{.Comment}}] {{len .RootFS.Layers}}' compat-import:plain
  eq import-history "|Imported from -" $D history --format '{{.CreatedBy}}|{{.Comment}}' compat-import:plain
  $D import "$imp/rootfs.tar" compat-import >/dev/null
  eq import-default-tag "compat-import:latest" $D image inspect -f '{{index .RepoTags 0}}' compat-import
  $D import - compat-import:stdin <"$imp/rootfs.tar" >/dev/null
  eq import-stdin "$release" $D run --rm compat-import:stdin cat /etc/alpine-release
  $D import "$imp/rootfs.tar.gz" compat-import:gz >/dev/null
  eq import-gzip "$release" $D run --rm compat-import:gz cat /etc/alpine-release
  $D import "$imp/rootfs.tar.bz2" compat-import:bz2 >/dev/null
  eq import-bzip2 "$release" $D run --rm compat-import:bz2 cat /etc/alpine-release
  # Docker decodes bzip2 itself, so a cut one is Go's unexpected EOF.
  head -c "$(($(wc -c <"$imp/rootfs.tar.bz2") / 2))" "$imp/rootfs.tar.bz2" >"$imp/cut.tar.bz2"
  fails import-bzip2-cut "Error response from daemon: unexpected EOF" $D import "$imp/cut.tar.bz2" compat-import:bad
  # As moby's saveArchive: a gzip or zstd archive is the layer as it came,
  # and the tar of any other is gzipped; the diff ID is the tar's either
  # way. Go's gzip and this engine's differ, so a gzipped layer's bytes do.
  layer_of() {
    $D save -o "$imp/saved.tar" "$1" || return 1
    python3 "$H/tar_members.py" layers <"$imp/saved.tar"
    layer_of_status=$?
    rm -f "$imp/saved.tar"
    return "$layer_of_status"
  }
  sha() { python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$1"; }
  kept() { printf '%s %s sha256:%s tar=%s' "$1" "$(wc -c <"$2" | tr -d ' ')" "$(sha "$2")" "$tar_id"; }
  tar_id=sha256:$(sha "$imp/rootfs.tar")
  eq import-layer-gzip-kept "$(kept gzip "$imp/rootfs.tar.gz")" layer_of compat-import:gz
  matches import-layer-tar-gzipped "^gzip [0-9]+ sha256:[0-9a-f]{64} tar=$tar_id\$" layer_of compat-import:plain
  matches import-layer-bzip2-gzipped "^gzip [0-9]+ sha256:[0-9a-f]{64} tar=$tar_id\$" layer_of compat-import:bz2
  # An import unpacks its layer, as a pull does, so an image no container
  # has used counts it unpacked.
  python3 -c 'import io, sys, tarfile, time
with tarfile.open(sys.argv[1], "w") as t:
    data = str(time.time_ns()).encode()
    m = tarfile.TarInfo("fresh")
    m.size = len(data)
    t.addfile(m, io.BytesIO(data))' "$imp/fresh.tar"
  $D rmi -f compat-import:fresh >/dev/null 2>&1
  $D import "$imp/fresh.tar" compat-import:fresh >/dev/null
  unpacked_import() {
    unpacked_rows=$(api GET "/images/json?manifests=1&filters=%7B%22reference%22%3A%5B%22compat-import%3Afresh%22%5D%7D") || return 1
    case $unpacked_rows in
      *'"Unpacked":'[1-9]*) echo yes ;;
      *) printf 'no: %s\n' "$unpacked_rows" ;;
    esac
  }
  eq import-size-unpacked yes unpacked_import
  $D rmi -f compat-import:fresh >/dev/null 2>&1
  # Docker runs xz from the engine host's PATH and says what it said; the
  # archives are made with this host's xz and zstd.
  if command -v xz >/dev/null 2>&1; then
    xz -c "$imp/rootfs.tar" >"$imp/rootfs.tar.xz"
    head -c 20000 "$imp/rootfs.tar.xz" >"$imp/cut.tar.xz"
    $D rmi -f compat-import:xz >/dev/null 2>&1
    $D import "$imp/rootfs.tar.xz" compat-import:xz >/dev/null
    eq import-xz "$release" $D run --rm compat-import:xz cat /etc/alpine-release
    matches import-layer-xz-gzipped "^gzip [0-9]+ sha256:[0-9a-f]{64} tar=$tar_id\$" layer_of compat-import:xz
    fails import-xz-cut "Error response from daemon: exit status 1: xz: (stdin): Unexpected end of input" $D import "$imp/cut.tar.xz" compat-import:bad
    $D rmi -f compat-import:xz >/dev/null 2>&1
  else
    # A proof run must not pass without them (CTRS-209): the engine runs the
    # host's xz and zstd, so a host without one is a broken suite, not a
    # shorter one.
    fail import-xz "xz on PATH" "xz is not on this host; install xz and run the section again"
    fail import-layer-xz-gzipped "xz on PATH" "xz is not on this host; install xz and run the section again"
    fail import-xz-cut "xz on PATH" "xz is not on this host; install xz and run the section again"
  fi
  if command -v zstd >/dev/null 2>&1; then
    zstd -q -c "$imp/rootfs.tar" >"$imp/rootfs.tar.zst"
    $D rmi -f compat-import:zst >/dev/null 2>&1
    $D import "$imp/rootfs.tar.zst" compat-import:zst >/dev/null
    eq import-zstd "$release" $D run --rm compat-import:zst cat /etc/alpine-release
    eq import-layer-zstd-kept "$(kept zstd "$imp/rootfs.tar.zst")" layer_of compat-import:zst
    (printf '\120\052\115\030\001\000\000\000X'; cat "$imp/rootfs.tar.zst") >"$imp/skippable.tar.zst"
    $D rmi -f compat-import:zst-skippable >/dev/null 2>&1
    $D import "$imp/skippable.tar.zst" compat-import:zst-skippable >/dev/null
    eq import-zstd-skippable "$release" $D run --rm compat-import:zst-skippable cat /etc/alpine-release
    eq import-layer-zstd-skippable-kept "$(kept zstd "$imp/skippable.tar.zst")" layer_of compat-import:zst-skippable
    $D rmi -f compat-import:zst-skippable >/dev/null 2>&1
    $D rmi -f compat-import:zst >/dev/null 2>&1
  else
    fail import-zstd "zstd on PATH" "zstd is not on this host; install zstd and run the section again"
    fail import-layer-zstd-kept "zstd on PATH" "zstd is not on this host; install zstd and run the section again"
    fail import-zstd-skippable "zstd on PATH" "zstd is not on this host; install zstd and run the section again"
    fail import-layer-zstd-skippable-kept "zstd on PATH" "zstd is not on this host; install zstd and run the section again"
  fi
  fails import-not-a-tar "unexpected EOF" $D import "$imp/bad.tar" compat-import:bad
  bad_layer=sha256:$(python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$imp/bad.tar")
  fails import-not-a-tar-layer "Error response from daemon: failed to unpack image: apply layer error for \"docker.io/library/compat-import:bad\": failed to extract layer $bad_layer: " $D import "$imp/bad.tar" compat-import:bad
  eq import-env-null "null" $D image inspect -f '{{json .Config.Env}}' compat-import:plain
  $D import -m "my message" "$imp/rootfs.tar" compat-import:msg >/dev/null
  eq import-message "my message||my message" sh -c "$D image inspect -f '{{.Comment}}' compat-import:msg; $D history --format '{{.CreatedBy}}|{{.Comment}}' compat-import:msg"
  entrypoint=$(cat <<'EOF'
ENTRYPOINT ["/bin/sh", "-c", "echo $A/$B/$C; pwd; id -un; exec \"$@\"", "--"]
EOF
)
  $D import -c 'CMD ["/bin/echo", "from-cmd"]' -c 'ENV A=1 B="two words"' -c 'ENV C three' -c 'WORKDIR /srv' -c 'WORKDIR sub' -c 'USER nobody' -c 'LABEL x=1 y="2 3"' -c 'EXPOSE 8080 53/udp' -c 'VOLUME /data' -c 'STOPSIGNAL SIGINT' -c 'HEALTHCHECK --interval=5s CMD true' -c 'ONBUILD RUN echo hi' -c "$entrypoint" "$imp/rootfs.tar" compat-import:changes >/dev/null
  eq import-changes-run "1/two words/three|/srv/sub|nobody|from-cmd" $D run --rm compat-import:changes
  eq import-changes-config '["A=1","B=two words","C=three"] {"x":"1","y":"2 3"} {"53/udp":{},"8080/tcp":{}} {"/data":{}} SIGINT ["RUN echo hi"] {"Test":["CMD-SHELL","true"],"Interval":5000000000}' $D image inspect -f '{{json .Config.Env}} {{json .Config.Labels}} {{json .Config.ExposedPorts}} {{json .Config.Volumes}} {{.Config.StopSignal}} {{json .Config.OnBuild}} {{json .Config.Healthcheck}}' compat-import:changes
  named cs-imp-c
  $D run -d --name cs-imp-c -P compat-import:changes sh -c 'trap "echo got-int; exit 0" INT; while :; do sleep 0.1; done' >/dev/null
  eq import-changes-expose "53/udp|8080/tcp" sh -c "$D port cs-imp-c | sed 's/ ->.*//' | sort -u"
  sleep 1
  $D stop -t 10 cs-imp-c >/dev/null
  eq import-changes-stop-signal-and-volume "got-int 0 /data" sh -c "echo \$($D logs cs-imp-c | tail -1) \$($D inspect -f '{{.State.ExitCode}} {{range .Mounts}}{{.Destination}}{{end}}' cs-imp-c)"
  named cs-imp-commit
  $D run --name cs-imp-commit "$I" true >/dev/null
  $D commit -c 'ENTRYPOINT ["/bin/echo"]' cs-imp-commit compat-import:commit >/dev/null
  eq change-entrypoint-clears-cmd '["/bin/echo"] null' $D image inspect -f '{{json .Config.Entrypoint}} {{json .Config.Cmd}}' compat-import:commit
  fails import-change-invalid "RUN is not a valid change command" $D import -c 'RUN echo' "$imp/rootfs.tar" compat-import:bad
  $D import --platform linux/amd64 "$imp/rootfs.tar" compat-import:amd64 >/dev/null
  eq import-platform "amd64 linux " $D image inspect -f '{{.Architecture}} {{.Os}} {{.Variant}}' compat-import:amd64
  image_keys() { api GET "/images/$1/json" | python3 "$H/keys_present.py" . "$2"; }
  eq import-no-variant "" image_keys compat-import:amd64 Variant
  $D import --platform linux/arm/v7 "$imp/rootfs.tar" compat-import:armv7 >/dev/null
  eq import-platform-variant "arm linux v7" $D image inspect -f '{{.Architecture}} {{.Os}} {{.Variant}}' compat-import:armv7
  port=$(awk 'BEGIN { srand(); print 20000 + int(rand() * 20000) }')
  named cs-imp-http
  $D run -d --name cs-imp-http -p "127.0.0.1:$port:8000" -v "$imp:/srv:ro" -w /srv "$PY" python3 -m http.server 8000 >/dev/null
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    if $D logs cs-imp-http 2>&1 | grep -q Serving; then break; fi
    sleep 0.5
  done
  url=http://127.0.0.1:$port/rootfs.tar
  eq import-url "Downloading from $url" sh -c "$D import $url compat-import:url | head -1"
  eq import-url-run "$release|Imported from $url" sh -c "$D run --rm compat-import:url cat /etc/alpine-release; $D image inspect -f '{{.Comment}}' compat-import:url"
  fails import-url-not-found "failed to GET http://127.0.0.1:$port/nosuch.tar with status 404" $D import "http://127.0.0.1:$port/nosuch.tar" compat-import:bad
  cleanup
  for t in plain latest stdin gz bz2 msg changes commit amd64 armv7 url bad; do $D rmi -f "compat-import:$t" >/dev/null 2>&1; done
  rm -r "$imp"
fi

if want build; then
  section "classic builder"
  ctx=$(mktemp -d "$TMPDIR/compat-build.XXXXXX") || exit 1
  printf 'FROM %s AS base\n' "$I" >"$ctx/Dockerfile"
  cat >>"$ctx/Dockerfile" <<'EOF'
ARG GREETING=hi
ENV G=$GREETING
RUN echo "$G" > /g
COPY . /ctx/
LABEL stage=base
FROM base
WORKDIR /w
CMD ["cat", "/g"]
EXPOSE 9000
EOF
  printf 'FROM %s\nRUN echo building\nRUN exit 3\n' "$I" >"$ctx/Dockerfile.fail"
  printf 'FROM %s\nRUN ["sh", "-c", "exit 4"]\n' "$I" >"$ctx/Dockerfile.exec"
  printf 'FROM %s\nCMD ["echo", "other"]\n' "$I" >"$ctx/Dockerfile.other"
  echo content >"$ctx/f.txt"
  echo ignored >"$ctx/skip.txt"
  echo skip.txt >"$ctx/.dockerignore"
  for t in one base other q api quiet; do $D rmi -f "compat-classic:$t" >/dev/null 2>&1; done
  classic() { DOCKER_BUILDKIT=0 $D build "$@"; }
  # moby's sanitizeRepoAndTags: ParseNormalizedNamed's words, and no digest.
  build_tag_said() { tar --no-xattrs -C "$ctx" -cf - Dockerfile | curl -sS --unix-socket "$SOCK" -X POST -H 'Content-Type: application/x-tar' --data-binary @- "http://engine/v1.47/build?q=1&t=$1"; }
  eq build-tag-uppercase '{"message":"invalid reference format: repository name (library/Bad) must be lowercase"}' build_tag_said Bad:Tag
  eq build-tag-format '{"message":"invalid reference format"}' build_tag_said a:b:c
  eq build-tag-digest '{"message":"build tag cannot contain a digest"}' build_tag_said "x@sha256:$(printf '0%.0s' $(seq 64))"
  classic_fails() {
    classic_out=$(DOCKER_BUILDKIT=0 $D build -f "$1" "$ctx" 2>&1)
    printf '%s\n%s\n' "$?" "$(printf '%s\n' "$classic_out" | tail -1)"
  }
  classic -t compat-classic:one --build-arg GREETING=hello --label extra=1 "$ctx" >/dev/null 2>&1
  eq classic-build-run "hello" $D run --rm compat-classic:one
  eq classic-build-config '/w {"extra":"1","stage":"base"} ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin","G=hello"] {"9000/tcp":{}}' $D image inspect -f '{{.Config.WorkingDir}} {{json .Config.Labels}} {{json .Config.Env}} {{json .Config.ExposedPorts}}' compat-classic:one
  eq classic-build-context ".dockerignore|Dockerfile|Dockerfile.exec|Dockerfile.fail|Dockerfile.other|f.txt" $D run --rm compat-classic:one ls -A /ctx
  classic -t compat-classic:base --target base "$ctx" >/dev/null 2>&1
  eq classic-build-target '["/bin/sh"] base' $D image inspect -f '{{json .Config.Cmd}} {{.Config.Labels.stage}}' compat-classic:base
  classic -t compat-classic:other -f "$ctx/Dockerfile.other" "$ctx" >/dev/null 2>&1
  eq classic-build-file "other" $D run --rm compat-classic:other
  qid=$(classic -q -t compat-classic:q "$ctx" 2>/dev/null)
  matches classic-build-quiet '^sha256:[0-9a-f]{64}$' printf '%s' "$qid"
  eq classic-build-quiet-id "$qid" $D image inspect -f '{{.Id}}' compat-classic:q
  eq classic-build-failure "3|The command '/bin/sh -c exit 3' returned a non-zero code: 3" classic_fails "$ctx/Dockerfile.fail"
  eq classic-build-failure-exec-form "4|The command 'sh -c exit 4' returned a non-zero code: 4" classic_fails "$ctx/Dockerfile.exec"
  tarball=$(mktemp "$TMPDIR/compat-build-ctx.XXXXXX") || exit 1
  python3 "$H/context_tar.py" "$tarball" "$ctx" Dockerfile Dockerfile.fail f.txt skip.txt .dockerignore
  stream=$(curl -sS --unix-socket "$SOCK" -X POST -H 'Content-Type: application/x-tar' --data-binary "@$tarball" "http://engine/v1.47/build?t=compat-classic:api")
  aux=$(printf '%s\n' "$stream" | tr -d '\r' | sed -n 's/^{"aux":{"ID":"\(sha256:[0-9a-f]*\)"}}$/\1/p' | tail -1)
  eq classic-build-api-id "$aux" $D image inspect -f '{{.Id}}' compat-classic:api
  short=$(printf '%s' "$aux" | cut -c8-19)
  has classic-build-api-built "{\"stream\":\"Successfully built $short\\n\"}" printf '%s' "$stream"
  has classic-build-api-tagged '{"stream":"Successfully tagged compat-classic:api\n"}' printf '%s' "$stream"
  # q=1 answers with the image's ID alone: moby sends the aux record to the
  # output it holds back for errors.
  quiet_stream=$(curl -sS --unix-socket "$SOCK" -X POST -H 'Content-Type: application/x-tar' --data-binary "@$tarball" "http://engine/v1.47/build?q=1&t=compat-classic:quiet")
  matches classic-build-api-quiet '^[{]"stream":"sha256:[0-9a-f]{64}\\n"[}]$' printf '%s' "$quiet_stream"
  has classic-build-api-error "{\"error\":\"The command '/bin/sh -c exit 3' returned a non-zero code: 3\",\"errorDetail\":{\"code\":3,\"message\":\"The command '/bin/sh -c exit 3' returned a non-zero code: 3\"}}" curl -sS --unix-socket "$SOCK" -X POST -H 'Content-Type: application/x-tar' --data-binary "@$tarball" "http://engine/v1.47/build?dockerfile=Dockerfile.fail"
  for t in one base other q api quiet; do $D rmi -f "compat-classic:$t" >/dev/null 2>&1; done
  rm -r "$ctx" "$tarball"

  section "build cache prune"
  # moby's builder accepts label and label! and prunes as if they were not
  # given, so system prune --filter label= reaches the build cache.
  prune_api() {
    curl -sS --unix-socket "$SOCK" -o "$TMPDIR/cs-build-prune" -w '%{http_code} ' -X POST "http://engine/v1.47/build/prune?filters=$1" && cat "$TMPDIR/cs-build-prune"
  }
  has build-prune-label-accepted '200 {"CachesDeleted":' prune_api '%7B%22label%22%3A%5B%22cs-none%22%5D%2C%22label%21%22%3A%5B%22cs%3Dnone%22%5D%7D'
  has build-prune-system-label "Total reclaimed space:" $D system prune -f --filter label=cs-build-prune-none
  has build-prune-invalid-filter "400 {\"message\":\"failed to prune build cache: invalid filter 'nope'\"}" prune_api '%7B%22nope%22%3A%5B%22x%22%5D%7D'
  has build-prune-one-value '400 {"message":"failed to prune build cache: filters expect only one value"}' prune_api '%7B%22id%22%3A%5B%22a%22%2C%22b%22%5D%7D'
  has build-prune-until-timestamp '200 {"CachesDeleted":' prune_api '%7B%22until%22%3A%5B%222000-01-01T00%3A00%3A00Z%22%5D%7D'
  rm -f "$TMPDIR/cs-build-prune"
fi

if want names; then
  section "image names"
  # One image under several names: inspect by any name or by its ID shows
  # every name, and the list makes one row of them. Names are in
  # containerd's order, by full name: docker.io/cs-names/... sorts before
  # docker.io/library/alpine and localhost:5000/... after it.
  names="cs-names/b:1 cs-names/a:1 localhost:5000/cs-names:1"
  for n in $names; do $D rmi "$n" >/dev/null 2>&1; done
  images_before=$($D info --format '{{.Images}}')
  digest=$($D image inspect -f '{{range .RepoDigests}}{{println .}}{{end}}' "$I" | sed -n 's/^alpine@//p' | head -n 1)
  for n in $names; do $D tag "$I" "$n"; done
  tags() { $D image inspect -f '{{range .RepoTags}}{{println .}}{{end}}' "$1" | grep -e cs-names -e "^$I\$"; }
  digests() { $D image inspect -f '{{range .RepoDigests}}{{println .}}{{end}}' "$1" | grep -e cs-names -e '^alpine@'; }
  rows() { api GET "/images/json?filters=%7B%22reference%22%3A%5B%22$1%22%5D%7D" | grep -oE '"Repo(Tags|Digests)":\[[^]]*\]'; }
  all_tags="cs-names/a:1|cs-names/b:1|$I|localhost:5000/cs-names:1"
  eq names-inspect-tags "$all_tags" tags cs-names/b:1
  eq names-inspect-tags-other-registry "$all_tags" tags localhost:5000/cs-names:1
  eq names-inspect-tags-by-id "$all_tags" tags "$($D image inspect -f '{{.Id}}' "$I")"
  eq names-inspect-digests "cs-names/a@$digest|cs-names/b@$digest|alpine@$digest|localhost:5000/cs-names@$digest" digests cs-names/a:1
  eq names-list-one-row "\"RepoDigests\":[\"cs-names/b@$digest\"]|\"RepoTags\":[\"cs-names/a:1\",\"cs-names/b:1\"]" rows 'cs-names/*'
  eq names-list-filter-each-name "\"RepoDigests\":[\"cs-names/a@$digest\"]|\"RepoTags\":[\"cs-names/a:1\"]" rows cs-names/a
  eq names-info-counts-images "$images_before" $D info --format '{{.Images}}'
  # ps's ancestor filter looks each value up as an image, as moby's
  # GetImage does, and lists the containers made from one it finds: a
  # registry's port is no tag, and a value naming no image lists none.
  named cs-names-anc
  $D tag "$I" localhost:5000/cs-names-anc >/dev/null
  $D create --name cs-names-anc localhost:5000/cs-names-anc >/dev/null
  ancestor() { $D ps -a --filter "ancestor=$1" --filter name=cs-names-anc --format '{{.Names}}'; }
  eq names-ancestor-registry-port "cs-names-anc" ancestor localhost:5000/cs-names-anc
  eq names-ancestor-by-tag "cs-names-anc" ancestor localhost:5000/cs-names-anc:latest
  eq names-ancestor-by-other-name "cs-names-anc" ancestor "$I"
  eq names-ancestor-no-such-image "" ancestor localhost:5000/cs-names-none
  eq names-ancestor-glob-is-no-image "" ancestor 'localhost:5000/cs-names-*'
  cleanup
  $D rmi localhost:5000/cs-names-anc >/dev/null 2>&1
  for n in $names; do $D rmi "$n" >/dev/null 2>&1; done

  section "errors name what the client named"
  # moby names a container in an error as the request did, or by its full
  # ID where its own check names it; kill's errors all say which kill.
  for n in cs-err-a cs-err-b cs-err-r cs-err-u; do named "$n"; done
  $D volume rm -f cs-err-v >/dev/null 2>&1
  $D network rm cs-err-n >/dev/null 2>&1
  $D volume create cs-err-v >/dev/null
  $D network create cs-err-n >/dev/null
  err_a=$($D create --name cs-err-a "$I")
  err_b=$($D create --name cs-err-b "$I")
  err_r=$($D run -d --name cs-err-r "$I" sleep 300)
  err_u=$($D create --name cs-err-u -v cs-err-v:/v "$I")
  conflict() { printf 'Conflict. The container name \\"/%s\\" is already in use by container \\"%s\\". You have to remove (or rename) that container to be able to reuse that name.' "$1" "$2"; }
  eq error-name-conflict "409 {\"message\":\"$(conflict cs-err-a "$err_a")\"}" said POST /containers/create?name=cs-err-a "{\"Image\":\"$I\"}"
  eq error-kill-not-running "409 {\"message\":\"cannot kill container: cs-err-a: container $err_a is not running\"}" said POST /containers/cs-err-a/kill
  eq error-kill-missing '404 {"message":"cannot kill container: cs-err-zz: No such container: cs-err-zz"}' said POST /containers/cs-err-zz/kill
  eq error-kill-bad-signal '400 {"message":"cannot kill container: cs-err-r: invalid signal: NOPE"}' said POST "/containers/cs-err-r/kill?signal=NOPE"
  eq error-rm-running '409 {"message":"cannot remove container \"cs-err-r\": container is running: stop the container before removing or force remove"}' said DELETE /containers/cs-err-r
  eq error-rm-running-by-id "409 {\"message\":\"cannot remove container \\\"$err_r\\\": container is running: stop the container before removing or force remove\"}" said DELETE "/containers/$err_r"
  $D pause cs-err-r >/dev/null
  eq error-rm-paused '409 {"message":"cannot remove container \"cs-err-r\": container is paused and must be unpaused first"}' said DELETE /containers/cs-err-r
  eq error-pause-paused "409 {\"message\":\"container $err_r is already paused\"}" said POST /containers/cs-err-r/pause
  $D unpause cs-err-r >/dev/null
  eq error-unpause-not-paused "500 {\"message\":\"Container $err_a is not paused\"}" said POST /containers/cs-err-a/unpause
  eq error-top-not-running "409 {\"message\":\"container $err_a is not running\"}" said GET /containers/cs-err-a/top
  eq error-exec-not-running "409 {\"message\":\"container $err_a is not running\"}" said POST /containers/cs-err-a/exec '{"Cmd":["true"]}'
  eq error-rename-taken "409 {\"message\":\"Error when allocating new name: $(conflict cs-err-b "$err_b")\"}" said POST "/containers/cs-err-a/rename?name=cs-err-b"
  eq error-rename-same '400 {"message":"Renaming a container with the same name as its current name"}' said POST "/containers/cs-err-a/rename?name=cs-err-a"
  eq error-rename-empty '400 {"message":"Neither old nor new names may be empty"}' said POST "/containers/cs-err-a/rename?name="
  eq error-rename-invalid '400 {"message":"Error when allocating new name: Invalid container name (/bad!), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed"}' said POST "/containers/cs-err-a/rename?name=bad%21"
  eq error-cp-missing-path '404 {"message":"Could not find the file /nope in container cs-err-r"}' said GET "/containers/cs-err-r/archive?path=/nope"
  eq error-volume-in-use "409 {\"message\":\"remove cs-err-v: volume is in use - [$err_u]\"}" said DELETE /volumes/cs-err-v
  eq error-disconnect-running "500 {\"message\":\"container $err_r is not connected to network cs-err-n\"}" said POST /networks/cs-err-n/disconnect '{"Container":"cs-err-r"}'
  eq error-disconnect-created "500 {\"message\":\"container $err_a is not connected to the network cs-err-n\"}" said POST /networks/cs-err-n/disconnect '{"Container":"cs-err-a"}'
  eq error-network-driver-unknown '404 {"message":"plugin \"cs-nosuch\" not found"}' said POST /networks/create '{"Name":"cs-err-x","Driver":"cs-nosuch"}'
  eq error-volume-driver-unknown '404 {"message":"create cs-err-x: error looking up volume plugin cs-nosuch: plugin \"cs-nosuch\" not found"}' said POST /volumes/create '{"Name":"cs-err-x","Driver":"cs-nosuch"}'
  loaded() { printf '%s' "$1" | curl -sS --unix-socket "$SOCK" -X POST -H 'Content-Type: application/x-tar' --data-binary @- -w ' %{http_code}' http://engine/v1.47/images/load | tr -d '\n'; }
  eq error-load-cut-short '{"error":"unexpected EOF","errorDetail":{"message":"unexpected EOF"}} 200' loaded nope
  eq error-load-empty '{"error":"unrecognized image format","errorDetail":{"message":"unrecognized image format"}} 200' loaded ''
  eq error-restart-policy-unknown "400 {\"message\":\"invalid restart policy: unknown policy 'bogus'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'\"}" said POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"RestartPolicy\":{\"Name\":\"bogus\"}}}"
  eq error-restart-policy-retries "400 {\"message\":\"invalid restart policy: maximum retry count can only be used with 'on-failure'\"}" said POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"RestartPolicy\":{\"Name\":\"always\",\"MaximumRetryCount\":2}}}"
  eq error-update-restart-policy-unknown "400 {\"message\":\"invalid restart policy: unknown policy 'bogus'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'\"}" said POST /containers/cs-err-a/update '{"RestartPolicy":{"Name":"bogus"}}'
  eq error-update-cpus-range "400 {\"message\":\"range of CPUs is from 0.01 to $NCPU.00, as there are only $NCPU CPUs available\"}" said POST /containers/cs-err-a/update '{"NanoCpus":99999999999999}'
  eq error-update-no-warnings '200 {"Warnings":null}' said POST /containers/cs-err-a/update '{"CpuShares":512}'
  for n in cs-err-m cs-err-rm; do named "$n"; done
  err_m=$($D create --name cs-err-m --memory 100m --memory-swap 200m "$I")
  err_rm=$($D create --name cs-err-rm --rm "$I")
  eq error-update-memory-over-swap "409 {\"message\":\"Cannot update container $err_m: Memory limit should be smaller than already set memoryswap limit, update the memoryswap at the same time\"}" said POST /containers/cs-err-m/update '{"Memory":314572800}'
  eq error-update-restart-auto-remove "409 {\"message\":\"Cannot update container $err_rm: Restart policy cannot be updated because AutoRemove is enabled for the container\"}" said POST /containers/cs-err-rm/update '{"RestartPolicy":{"Name":"always"}}'
  cleanup
  $D volume rm -f cs-err-v >/dev/null 2>&1
  $D network rm cs-err-n >/dev/null 2>&1
fi

if want order; then
  section "container order"
  # Newest first by the full creation time, so containers made within one
  # second list in the reverse of the order they were made in. A limit
  # (-n, -l) takes the newest, stopped ones too, after the filters.
  for n in cs-ord-1 cs-ord-2 cs-ord-3 cs-ord-4 cs-ord-5 cs-ord-6; do named "$n"; done
  $D run -d --name cs-ord-1 "$I" sleep 300 >/dev/null
  for n in cs-ord-2 cs-ord-3 cs-ord-4 cs-ord-5; do $D create --name "$n" "$I" true >/dev/null; done
  $D run -d --name cs-ord-6 "$I" sleep 300 >/dev/null
  eq ps-newest-first "cs-ord-6|cs-ord-5|cs-ord-4|cs-ord-3|cs-ord-2|cs-ord-1" $D ps -a --filter name=cs-ord- --format '{{.Names}}'
  eq ps-running-newest-first "cs-ord-6|cs-ord-1" $D ps --filter name=cs-ord- --format '{{.Names}}'
  eq ps-last-takes-stopped "cs-ord-6|cs-ord-5|cs-ord-4" $D ps -n 3 --filter name=cs-ord- --format '{{.Names}}'
  $D stop -t 0 cs-ord-6 >/dev/null
  eq ps-latest "cs-ord-6" $D ps -l --filter name=cs-ord- --format '{{.Names}}'
  newest() { api GET "/containers/json?limit=$1&filters=%7B%22name%22%3A%5B%22cs-ord-%22%5D%7D" | grep -oE '"Names":\["/cs-ord-[0-9]"' | tr -d '"[/' | cut -d: -f2; }
  eq ps-limit-api "cs-ord-6|cs-ord-5" newest 2
  cleanup
fi

if want sizes; then
  section "image sizes"
  # API 1.47 as Docker 29's containerd store answers it: an image's Size is
  # its content plus its unpacked layers, Manifests come when asked for and
  # show which containers use them (the CLI's in-use mark), and Containers
  # is -1 before API 1.51.
  # A pull fetches the host platform's attestation with it.
  setup_pull "public.ecr.aws/docker/library/$I" || exit 1
  named cs-size
  $D run -d --name cs-size "$I" sleep 300 >/dev/null
  sizes=$(python3 "$H/image_sizes.py" "$SOCK" "$I" "$($D inspect -f '{{.Id}}' cs-size)")
  for c in list size image absent attestations attestation-here inspect; do
    eq "image-size-$c" "$c yes" sh -c 'printf "%s\n" "$1" | grep "^$2 "' _ "$sizes" "$c"
  done
  eq image-in-use-mark "U" sh -c "$D images '$I' | awk 'NR == 2 { print \$NF }'"
  # A pull unpacks what it fetched, so an image no container has used
  # counts its layers unpacked. No other check runs this one.
  fresh=public.ecr.aws/docker/library/hello-world:latest
  $D rmi -f "$fresh" >/dev/null 2>&1
  setup_pull "$fresh" || exit 1
  unpacked_now() {
    unpacked_rows=$(api GET "/images/json?manifests=1&filters=%7B%22reference%22%3A%5B%22$fresh%22%5D%7D") || return 1
    case $unpacked_rows in
      *'"Unpacked":'[1-9]*) echo yes ;;
      *) printf 'no: %s\n' "$unpacked_rows" ;;
    esac
  }
  eq image-size-unpacked-at-pull yes unpacked_now
  $D rmi -f "$fresh" >/dev/null 2>&1
  cleanup
fi

if want rootfs; then
  section "container sizes"
  # With size=1, SizeRw is what the container's writable layer takes, as
  # du counts it, and SizeRootFs adds its init layer and its image's
  # unpacked layers. Without it, neither field is there.
  named cs-rw
  $D run -d --name cs-rw "$I" sleep 300 >/dev/null
  rw_id=$($D inspect -f '{{.Id}}' cs-rw)
  listed() { api GET "/containers/json?${2:-}filters=%7B%22id%22%3A%5B%22$rw_id%22%5D%7D" | grep -oE "\"$1\":[0-9]+" | cut -d: -f2; }
  inspected() { api GET "/containers/$rw_id/json?${2:-}" | grep -oE "\"$1\":[0-9]+" | cut -d: -f2; }
  rw_before=$(listed SizeRw size=1\&)
  $D exec cs-rw dd if=/dev/zero of=/grown bs=1024 count=64 2>/dev/null
  rw=$(listed SizeRw size=1\&)
  root=$(listed SizeRootFs size=1\&)
  unpacked=$(api GET "/images/json?manifests=1&filters=%7B%22reference%22%3A%5B%22$I%22%5D%7D" | grep -oE '"Unpacked":[1-9][0-9]*' | cut -d: -f2)
  eq rootfs-rw-grows-by-a-file "65536" echo "$((rw - ${rw_before:-0}))"
  eq rootfs-adds-the-image "yes" sh -c '[ "$(($2 - $1 - $3))" -ge 0 ] && [ "$(($2 - $1 - $3))" -lt 65536 ] && echo yes' _ "${rw:-0}" "${root:-0}" "${unpacked:-0}"
  # The rest is the init layer: /, /dev, /dev/pts, /dev/shm and /etc, as
  # du counts five directories.
  eq rootfs-adds-the-init-layer 20480 echo "$((${root:-0} - ${rw:-0} - ${unpacked:-0}))"
  eq rootfs-inspect-matches-list "$rw $root" sh -c "$D inspect -s -f '{{.SizeRw}} {{.SizeRootFs}}' cs-rw"
  eq rootfs-api-inspect "$rw|$root" sh -c 'printf "%s\n%s\n" "$1" "$2"' _ "$(inspected SizeRw size=1)" "$(inspected SizeRootFs size=1)"
  eq rootfs-absent-without-size "|" sh -c 'printf "%s|%s" "$1" "$2"' _ "$(listed SizeRw)" "$(inspected SizeRw)"
  has ps-size-virtual " (virtual " $D ps -s --filter "id=$rw_id" --format '{{.Size}}'
  eq rootfs-rw-fresh "4096" echo "${rw_before:-0}"
  # A prune reclaims what the removed containers' writable layers take, and
  # its event says so.
  named cs-pruned
  $D run --name cs-pruned --label cs-pruned=1 "$I" sh -c 'head -c 65536 /dev/zero >/z' >/dev/null
  sleep 1
  prune_since=$(date +%s)
  reclaimed() { api POST '/containers/prune?filters=%7B%22label%22%3A%5B%22cs-pruned%3D1%22%5D%7D' | grep -oE '"SpaceReclaimed":[0-9]+' | cut -d: -f2; }
  eq container-prune-reclaims-the-layer 69632 reclaimed
  eq container-prune-event-reclaimed 69632 $D events --since "$prune_since" --until "$(($(date +%s) + 1))" --filter type=container --filter event=prune --format '{{.Actor.Attributes.reclaimed}}'
  cleanup

  section "container root"
  # A container's mount points are in an init layer between its image and
  # its writable layer, as Docker's: diff, commit and SizeRw never see
  # them, export does, and what a container itself changes there is its own.
  # The bare image lacks every one of them.
  tm="$H/tar_members.py"
  named cs-bare-src
  $D create --name cs-bare-src "$I" true >/dev/null
  $D export cs-bare-src >"$TMPDIR/cs-bare-src.tar"
  python3 "$tm" strip .dockerenv dev proc sys etc/hosts etc/hostname etc/resolv.conf etc/mtab <"$TMPDIR/cs-bare-src.tar" >"$TMPDIR/cs-bare.tar"
  $D import -c 'CMD ["/bin/sh"]' "$TMPDIR/cs-bare.tar" compat-bare:1 >/dev/null
  rm -f "$TMPDIR/cs-bare-src.tar" "$TMPDIR/cs-bare.tar"
  for image in "$I" compat-bare:1; do
    case $image in compat-bare:1) c=cs-root-bare ;; *) c=cs-root ;; esac
    named "$c"
    $D run --name "$c" "$image" true
    eq "$c-diff" "" $D diff "$c"
    eq "$c-size-rw" "4096" sh -c "$D inspect -s -f '{{.SizeRw}}' $c"
    eq "$c-commit-adds-no-layer" "$($D image inspect -f '{{json .RootFS.Layers}}' "$image")" sh -c "$D commit $c compat-root:$c >/dev/null && $D image inspect -f '{{json .RootFS.Layers}}' compat-root:$c"
    $D rmi compat-root:"$c" >/dev/null 2>&1
    eq "$c-export-init-layer" "f 755 0 .dockerenv|d 755 0 dev|f 755 0 dev/console|d 755 0 dev/pts|d 755 0 dev/shm|f 755 0 etc/hostname|f 755 0 etc/hosts|l 777 0 etc/mtab -> /proc/mounts|f 755 0 etc/resolv.conf|d 755 0 proc|d 755 0 sys" sh -c "$D export $c | python3 '$tm' list .dockerenv dev dev/console dev/pts dev/shm etc/hostname etc/hosts etc/mtab etc/resolv.conf proc sys"
  done
  eq export-modes-without-file-type "0" sh -c "$D export cs-root | python3 '$tm' typed"
  named cs-root-own
  $D run --name cs-root-own -v /data "$I" sh -c 'echo x >> /.dockerenv; rm /etc/mtab; touch /etc/added'
  # Docker lists changes in no set order.
  eq diff-own-changes-to-the-init-layer "A /data|A /etc/added|C /.dockerenv|C /etc|D /etc/mtab" sh -c "$D diff cs-root-own | sort"
  cleanup
  $D rmi compat-bare:1 >/dev/null 2>&1
fi

if want terminal; then
  section "terminal"
  # A container's or exec's terminal has the client's size before its
  # program starts, as runc sets the console size Docker passes it.
  eq tty-run-initial-size "20/20" python3 "$H/tty_size.py" 20 $D run --rm -t "$I" stty size
  eq tty-run-interactive-initial-size "10/10" python3 "$H/tty_size.py" 10 $D run --rm -it "$I" stty size
  named cs-tty
  $D run -d --name cs-tty "$I" sleep 300 >/dev/null
  eq tty-exec-initial-size "20/20" python3 "$H/tty_size.py" 20 $D exec -t cs-tty stty size
  eq tty-exec-interactive-initial-size "10/10" python3 "$H/tty_size.py" 10 $D exec -it cs-tty stty size
  cleanup
fi

if want copy; then
  section "copy"
  # moby's TarResourceRebase names members under the path's base, as
  # given: "/" for the root, "." for dir/., the name for anything else.
  named cs-cp-names
  $D create --name cs-cp-names "$I" true >/dev/null
  cp_names() { $D cp "cs-cp-names:$1" - | tar -tf - 2>/dev/null | head -3; }
  eq cp-root-member-names "/|/.dockerenv|/bin/" cp_names /
  eq cp-dot-member-names "./|./alpine-release|./apk/" cp_names /etc/.
  # docker cp and export archive a hard link as a link to the name its
  # inode went under first; cp unpacks each member's times, a directory's
  # once everything in it is there, and keeps a zero time, as Docker does.
  tm="$H/tar_members.py"
  named cs-cp
  $D run -d --name cs-cp "$I" sh -c 'mkdir -p /d && echo x > /d/a && ln /d/a /d/b && exec sleep 300' >/dev/null
  eq cp-out-hard-link "f 644 2 d/a|h 644 0 d/b -> d/a" sh -c "$D cp cs-cp:/d - | python3 '$tm' list d/a d/b"
  eq export-hard-link "f 644 2 d/a|h 644 0 d/b -> d/a" sh -c "$D export cs-cp | python3 '$tm' list d/a d/b"
  # A directory's member name ends in a slash, as moby's canonicalTarName writes it.
  eq cp-out-dir-names "d/|d/a|d/b" sh -c "$D cp cs-cp:/d - | tar -t"
  eq export-dir-names "d/|d/a|d/b" sh -c "$D export cs-cp | tar -t | grep '^d/'"
  $D exec cs-cp mkdir /in
  python3 "$tm" write >"$TMPDIR/cs-cp.tar"
  eq cp-in-accepted "200" api_archive cs-cp "$TMPDIR/cs-cp.tar" path=/in
  rm -f "$TMPDIR/cs-cp.tar"
  eq cp-in-times "/in/t 1000000000 1000000000|/in/t/sub 1100000000 1100000000|/in/t/zdir 0 0|/in/t/f 1200000000 1200000000|/in/t/l 1300000000 1300000000|/in/t/zero 0 0" $D exec cs-cp stat -c '%n %Y %X' /in/t /in/t/sub /in/t/zdir /in/t/f /in/t/l /in/t/zero
  eq cp-in-hard-link "2 same" $D exec cs-cp sh -c '[ "$(stat -c %i /in/t/f)" = "$(stat -c %i /in/t/h)" ] && echo "$(stat -c %h /in/t/f) same"'
  # An upload may be compressed as an import may: Docker decodes bzip2 and
  # zstd itself and runs xz from the engine host's PATH, saying what it
  # said. The archives are made with this host's programs.
  python3 "$tm" write >"$TMPDIR/cs-cp.tar"
  cp_in() { api_archive cs-cp "$1" "path=$2" && echo && $D exec cs-cp cat "$2/t/sub/g"; }
  for c in bzip2:bz2 xz:xz zstd:zst; do
    program=${c%%:*}
    if command -v "$program" >/dev/null 2>&1; then
      "$program" -q -c "$TMPDIR/cs-cp.tar" >"$TMPDIR/cs-cp.tar.${c#*:}"
      $D exec cs-cp mkdir "/in-$program"
      eq "cp-in-$program" "200|x" cp_in "$TMPDIR/cs-cp.tar.${c#*:}" "/in-$program"
    elif [ "$program" = bzip2 ]; then
      skip "cp-in-$program" "no $program here to make the archive"
    else
      # xz and zstd are prerequisites of a proof run, not optional (CTRS-209).
      fail "cp-in-$program" "$program on PATH" "no $program here to make the archive"
    fi
  done
  if [ -f "$TMPDIR/cs-cp.tar.xz" ]; then
    head -c 100 "$TMPDIR/cs-cp.tar.xz" >"$TMPDIR/cs-cp-cut.tar.xz"
    $D exec cs-cp mkdir /in-cut
    eq cp-in-xz-cut '{"message":"exit status 1: xz: (stdin): Unexpected end of input\n"}|500' api_archive cs-cp "$TMPDIR/cs-cp-cut.tar.xz" path=/in-cut
  elif command -v xz >/dev/null 2>&1; then
    fail cp-in-xz-cut "cut xz archive" "xz made no archive at $TMPDIR/cs-cp.tar.xz"
  else
    fail cp-in-xz-cut "xz on PATH" "no xz here to make the archive"
  fi
  if [ -f "$TMPDIR/cs-cp.tar.bz2" ]; then
    head -c "$(($(wc -c <"$TMPDIR/cs-cp.tar.bz2") / 2))" "$TMPDIR/cs-cp.tar.bz2" >"$TMPDIR/cs-cp-cut.tar.bz2"
    $D exec cs-cp mkdir /in-cut-bzip2
    eq cp-in-bzip2-cut '{"message":"unexpected EOF"}|500' api_archive cs-cp "$TMPDIR/cs-cp-cut.tar.bz2" path=/in-cut-bzip2
  else
    skip cp-in-bzip2-cut "no bzip2 here to make the archive"
  fi
  rm -f "$TMPDIR"/cs-cp.tar* "$TMPDIR/cs-cp-cut.tar.xz" "$TMPDIR/cs-cp-cut.tar.bz2"
  cleanup

  section "copy owners"
  # Each unpacked member is owned as its header says, with or without
  # copyUIDGID, as Docker unpacks it; a hard link's header owns the inode
  # it shares, which drops its set-uid bit. With copyUIDGID and a
  # container user, every member is that user's, looked up in the
  # container's own /etc/passwd and /etc/group, running or not.
  python3 "$tm" owned >"$TMPDIR/cs-own.tar"
  owners() { $D exec "$1" sh -c "cd $2 && stat -c '%n %u:%g %a' o o/f o/l o/h o/big" | tr '\n' ' '; }
  status_of() { "$@" | tail -c 3; }
  named cs-own
  $D run -d --name cs-own "$I" sh -c 'mkdir /a && exec sleep 300' >/dev/null
  eq cp-in-owners-accepted "200" api_archive cs-own "$TMPDIR/cs-own.tar" path=/tmp
  eq cp-in-archive-owners "o 502:20 755 o/f 1005:1006 755 o/l 1003:1004 777 o/h 1005:1006 755 o/big 3000000:3000001 2644 " owners cs-own /tmp
  api_archive cs-own "$TMPDIR/cs-own.tar" path=/a\&copyUIDGID=1 >/dev/null
  eq cp-in-copyuidgid-without-user "o 502:20 755 o/f 1005:1006 755 o/l 1003:1004 777 o/h 1005:1006 755 o/big 3000000:3000001 2644 " owners cs-own /a
  echo local >"$TMPDIR/cs-own-local"
  $D cp "$TMPDIR/cs-own-local" cs-own:/tmp/local
  eq cp-cli-keeps-local-owner "$(id -u):$(id -g)" $D exec cs-own stat -c '%u:%g' /tmp/local
  named cs-own-src
  $D run --name cs-own-src "$I" sh -c 'sed -i "s/^nobody:x:65534:65534:/nobody:x:7777:7778:/" /etc/passwd && addgroup -g 8765 cpgrp && adduser -D -u 4321 -G cpgrp cpuser && addgroup -g 9999 extra && addgroup cpuser extra'
  $D commit -c 'USER cpuser' cs-own-src compat-cp-users:1 >/dev/null
  for case in nobody:7777:7778 cpuser@extra:4321:9999 4321:4321:8765 1234:1234:0 1234@5678:1234:5678 image:4321:8765; do
    user=$(printf '%s' "${case%%:*}" | tr @ :)
    ids=${case#*:}
    for state in running created; do
      named cs-own-u
      if [ "$user" = image ]; then
        $D create --name cs-own-u compat-cp-users:1 sleep 300 >/dev/null
      else
        $D create --name cs-own-u -u "$user" compat-cp-users:1 sleep 300 >/dev/null
      fi
      [ "$state" = running ] && $D start cs-own-u >/dev/null
      api_archive cs-own-u "$TMPDIR/cs-own.tar" path=/tmp\&copyUIDGID=1 >/dev/null
      [ "$state" = created ] && $D start cs-own-u >/dev/null
      eq "cp-a-user-$user-$state" "o $ids 755 o/f $ids 755 o/l $ids 777 o/h $ids 755 o/big $ids 2644 " owners cs-own-u /tmp
      $D rm -f cs-own-u >/dev/null
    done
  done
  for case in 'nosuch|user "nosuch" in container: no matching entries in passwd file' 'nobody:nosuch|group "nosuch" in container: no matching entries in group file' 'nosuch:1|user "nosuch" in container: no matching entries in passwd file'; do
    named cs-own-bad
    $D create --name cs-own-bad -u "${case%%|*}" compat-cp-users:1 >/dev/null
    fails "cp-a-unknown-${case%%|*}" "Error response from daemon: failed to look up ${case#*|}" $D cp -a "$TMPDIR/cs-own-local" cs-own-bad:/tmp/local
    eq "cp-a-unknown-${case%%|*}-status" "400" status_of api_archive cs-own-bad "$TMPDIR/cs-own.tar" path=/tmp\&copyUIDGID=1
    $D rm -f cs-own-bad >/dev/null
  done
  named cs-own-nopw-src
  $D create --name cs-own-nopw-src "$I" true >/dev/null
  $D export cs-own-nopw-src | python3 "$tm" strip etc/passwd >"$TMPDIR/cs-own-nopw.tar"
  $D import "$TMPDIR/cs-own-nopw.tar" compat-cp-nopw:1 >/dev/null
  rm -f "$TMPDIR/cs-own-nopw.tar"
  for case in '1000|1000:0' '1000:wheel|1000:10' 'who|failed to look up user "who" in container: open /etc/passwd: no such file or directory'; do
    named cs-own-nopw
    $D create --name cs-own-nopw -u "${case%%|*}" compat-cp-nopw:1 sleep 300 >/dev/null
    case ${case#*|} in
      failed*) fails "cp-a-no-passwd-${case%%|*}" "Error response from daemon: ${case#*|}" $D cp -a "$TMPDIR/cs-own-local" cs-own-nopw:/tmp/local ;;
      *)
        $D cp -a "$TMPDIR/cs-own-local" cs-own-nopw:/tmp/local
        eq "cp-a-no-passwd-${case%%|*}" "${case#*|}" sh -c "$D start cs-own-nopw >/dev/null && $D exec cs-own-nopw stat -c '%u:%g' /tmp/local"
        ;;
    esac
    $D rm -f cs-own-nopw >/dev/null
  done
  cleanup
  $D rmi compat-cp-users:1 compat-cp-nopw:1 >/dev/null 2>&1
  rm -f "$TMPDIR/cs-own.tar" "$TMPDIR/cs-own-local"
fi

if want info; then
  section "engine info and missing images"
  # /info names the drivers the engine has: these at least, and log's
  # none, which needs no driver, is not listed. A missing image is named as
  # Docker normalizes the reference: the default tag, no docker.io/library.
  plugins() { $D info --format "{{range .Plugins.$1}}{{println .}}{{end}}" | grep -x -e "$2"; }
  eq info-plugins-volume '["local"]' $D info --format '{{json .Plugins.Volume}}'
  eq info-plugins-network "bridge|host|null" plugins Network 'bridge\|host\|null'
  eq info-plugins-log "fluentd|gelf|json-file|local|syslog" plugins Log 'fluentd\|gelf\|json-file\|local\|syslog\|none'
  eq info-plugins-authorization null $D info --format '{{json .Plugins.Authorization}}'
  missing="Error response from daemon: No such image: cs-missing:latest"
  fails no-such-image-default-tag "$missing" $D image inspect cs-missing
  fails no-such-image-tag "No such image: cs-missing:2" $D image inspect docker.io/library/cs-missing:2
  fails no-such-image-registry "No such image: ghcr.io/o/cs-missing:latest" $D image inspect ghcr.io/o/cs-missing
  fails no-such-image-id "No such image: sha256:$(printf '0%.0s' $(seq 64))" $D image inspect "$(printf '0%.0s' $(seq 64))"
  fails no-such-image-rmi "$missing" $D rmi cs-missing
  fails no-such-image-tag-source "$missing" $D tag cs-missing cs-missing:2
  fails no-such-image-history "$missing" $D history cs-missing
  fails no-such-image-save "$missing" $D save -o "$TMPDIR/cs-missing.tar" cs-missing
  has no-such-image-create '{"message":"No such image: cs-missing:latest"}' api POST /containers/create '{"Image":"cs-missing"}'
  has no-such-image-platform "{\"message\":\"image with reference $I was found but does not provide the specified platform (linux/386)\"}" api POST '/containers/create?platform=linux/386' "{\"Image\":\"$I\"}"
  # moby's WriteJSON ends every body, an error's too, with a newline.
  last_byte() { curl -sS --unix-socket "$SOCK" "http://engine/v1.47$1" | tail -c 1 | od -An -tx1 | tr -d ' '; }
  eq json-body-newline 0a last_byte /version
  eq json-error-body-newline 0a last_byte /containers/cs-absent/json
  # The ping tells a client the node is in no swarm, so the CLI hides the
  # swarm manager's options; it is never cached.
  ping_headers() { curl -sS --unix-socket "$SOCK" -D - -o /dev/null "http://engine$1" | tr -d '\r' | grep -i -e '^swarm:' -e '^cache-control:' -e '^pragma:' | sort -f; }
  eq ping-swarm-inactive "Cache-Control: no-cache, no-store, must-revalidate|Pragma: no-cache|Swarm: inactive" ping_headers /_ping
  eq ping-versioned-swarm-inactive "Cache-Control: no-cache, no-store, must-revalidate|Pragma: no-cache|Swarm: inactive" ping_headers /v1.47/_ping
  eq info-swarm-inactive '{"NodeID":"","NodeAddr":"","LocalNodeState":"inactive","ControlAvailable":false,"Error":"","RemoteManagers":null}' $D info --format '{{json .Swarm}}'
fi

if want networks; then
  section "endpoint DNS names"
  # libnetwork makes an endpoint at each start, with an ID of its own, and
  # inspect and network inspect show the interface's MAC address.
  named cs-ep
  $D run -d --name cs-ep "$I" sleep 300 >/dev/null
  ep_id() { $D inspect -f '{{.NetworkSettings.Networks.bridge.EndpointID}}' cs-ep; }
  ep_mac() { $D inspect -f '{{.NetworkSettings.Networks.bridge.MacAddress}}' cs-ep; }
  ep_listed_mac() { $D network inspect -f '{{range .Containers}}{{if eq .Name "cs-ep"}}{{.MacAddress}}{{end}}{{end}}' bridge; }
  ep_first_id=$(ep_id)
  ep_own_id() { case $(ep_id) in "$($D inspect -f '{{.Id}}' cs-ep)") echo "the container's" ;; *) ep_id | grep -Ec '^[0-9a-f]{64}$' ;; esac; }
  eq endpoint-id-its-own 1 ep_own_id
  ep_iface_mac=$($D exec cs-ep cat /sys/class/net/eth0/address)
  eq endpoint-mac-the-interfaces "$ep_iface_mac" ep_mac
  eq endpoint-mac-listed "$ep_iface_mac" ep_listed_mac
  $D restart -t 0 cs-ep >/dev/null
  ep_renewed() { [ "$(ep_id)" != "$ep_first_id" ] && [ "$(ep_mac)" = "$($D exec cs-ep cat /sys/class/net/eth0/address)" ] && echo renewed; }
  eq endpoint-new-each-start renewed ep_renewed
  # moby's buildEndpointDNSNames: on a user-defined network, from the first
  # start on, the name, aliases, short ID and hostname, each once; never on
  # the default bridge.
  for n in cs-dn cs-dn-bridge; do named "$n"; done
  $D network rm cs-dn-net >/dev/null 2>&1
  $D network create cs-dn-net >/dev/null
  dn_id=$($D create --name cs-dn --network cs-dn-net --network-alias cs-dn-alias --hostname cs-dn-host "$I" sleep 300)
  $D run -d --name cs-dn-bridge "$I" sleep 300 >/dev/null
  dns_names() { $D inspect -f "{{json (index .NetworkSettings.Networks \"$2\").DNSNames}}" "$1"; }
  dn_lifecycle() {
    dns_names cs-dn cs-dn-net
    $D start cs-dn >/dev/null && dns_names cs-dn cs-dn-net
    $D stop -t 0 cs-dn >/dev/null && dns_names cs-dn cs-dn-net
    dns_names cs-dn-bridge bridge
  }
  dn_names="[\"cs-dn\",\"cs-dn-alias\",\"$(printf '%.12s' "$dn_id")\",\"cs-dn-host\"]"
  eq dns-names-lifecycle "null|$dn_names|$dn_names|null" dn_lifecycle
  cleanup
  $D network rm cs-dn-net >/dev/null 2>&1

  section "an endpoint's network ID"
  # moby keeps an endpoint's NetworkID once the container has run there and
  # finds the network by it: empty before the first start, kept when the
  # network goes, and named in the next start's error, even when a network
  # of the same name has come back.
  named cs-lost
  $D network rm cs-lost-net >/dev/null 2>&1
  lost_net=$($D network create cs-lost-net)
  $D create --name cs-lost --network cs-lost-net "$I" true >/dev/null
  lost_id() { $D inspect -f '{{(index .NetworkSettings.Networks "cs-lost-net").NetworkID}}' cs-lost; }
  lost_story() {
    printf 'created=%s\n' "$(lost_id)"
    $D start -a cs-lost >/dev/null
    $D network rm cs-lost-net >/dev/null
    [ "$(lost_id)" = "$lost_net" ] && echo kept
    $D network create cs-lost-net >/dev/null
    said POST /containers/cs-lost/start
  }
  eq network-lost-keeps-its-id "created=|kept|404 {\"message\":\"failed to set up container networking: network $lost_net not found\"}" lost_story
  cleanup
  $D network rm cs-lost-net >/dev/null 2>&1

  section "network prune"
  nets() { $D network ls --filter label=compat.net --format '{{.Name}}' | sort | tr '\n' ' '; }
  prune() { $D network prune -f --filter label=compat.net=1 "$@" >/dev/null; }
  for n in cs-net-used cs-net-stopped cs-net-free cs-net-other; do $D network rm "$n" >/dev/null 2>&1; done
  for n in cs-net-used cs-net-stopped cs-net-free; do $D network create --label compat.net=1 "$n" >/dev/null; done
  $D network create --label compat.net=2 cs-net-other >/dev/null
  named cs-net-run
  named cs-net-stop
  $D run -d --name cs-net-run --network cs-net-used "$I" sleep 300 >/dev/null
  $D create --name cs-net-stop --network cs-net-stopped "$I" true >/dev/null
  prune --filter until=1h
  eq network-prune-until-duration-keeps-new "cs-net-free cs-net-other cs-net-stopped cs-net-used " nets
  prune --filter until=2000-01-01T00:00:00Z
  eq network-prune-until-past-keeps-new "cs-net-free cs-net-other cs-net-stopped cs-net-used " nets
  sleep 2
  prune --filter until=1s
  eq network-prune-until-duration "cs-net-other cs-net-used " nets
  $D network create --label compat.net=1 cs-net-free >/dev/null
  prune --filter until=2099-01-01T00:00:00Z
  eq network-prune-until-rfc3339 "cs-net-other cs-net-used " nets
  $D network create --label compat.net=1 cs-net-free >/dev/null
  prune --filter "until=$(($(date +%s) + 5))"
  eq network-prune-until-unix "cs-net-other cs-net-used " nets
  $D network create --label compat.net=1 cs-net-free >/dev/null
  $D network prune -f --filter label=compat.net --filter label!=compat.net=2 --filter until=24h >/dev/null
  eq network-prune-label-not-and-until "cs-net-free cs-net-other cs-net-used " nets
  eq network-prune-api '{"NetworksDeleted":["cs-net-free"]}' api POST "/networks/prune?filters=%7B%22label%22%3A%5B%22compat.net%22%5D%2C%22label!%22%3A%5B%22compat.net%3D2%22%5D%7D"
  eq network-prune-label-not "cs-net-other cs-net-used " nets
  fails network-prune-until-invalid 'failed to parse value as time or duration: invalid seconds "abc": invalid syntax' $D network prune -f --filter label=compat.net=none --filter until=abc
  fails network-prune-until-twice "more than one until filter specified" $D network prune -f --filter label=compat.net=none --filter until=1h --filter until=2h
  cleanup
  for n in cs-net-used cs-net-stopped cs-net-free cs-net-other; do $D network rm "$n" >/dev/null 2>&1; done

  section "network endpoints"
  # With enable_icc=false a network's containers do not reach one another,
  # by name or address, and still reach the gateway and resolve names.
  # network connect keeps --driver-opt, and an endpoint shows the Aliases
  # and DriverOpts its request gave, as given. Removing a network in use
  # names its endpoints.
  for n in cs-icc-off cs-icc-on cs-ep cs-ep1; do $D network rm "$n" >/dev/null 2>&1; done
  $D network create -o com.docker.network.bridge.enable_icc=false cs-icc-off >/dev/null
  $D network create cs-icc-on >/dev/null
  eq network-icc-option '{"com.docker.network.bridge.enable_icc":"false"}' $D network inspect -f '{{json .Options}}' cs-icc-off
  for net in cs-icc-off cs-icc-on; do
    named "$net-srv"
    named "$net-cli"
    $D run -d --name "$net-srv" --network "$net" -w /tmp "$PY" python3 -m http.server 8080 >/dev/null
    $D run -d --name "$net-cli" --network "$net" "$I" sleep 300 >/dev/null
    for _ in $(seq 50); do
      $D exec "$net-srv" wget -q -O /dev/null http://127.0.0.1:8080/ 2>/dev/null && break
      sleep 0.2
    done
  done
  peers() {
    peers_ip=$($D inspect -f "{{(index .NetworkSettings.Networks \"$1\").IPAddress}}" "$1-srv")
    peers_gw=$($D network inspect -f '{{(index .IPAM.Config 0).Gateway}}' "$1")
    $D exec "$1-cli" sh -c "for to in $1-srv $peers_ip; do wget -q -T 2 -O /dev/null http://\$to:8080/ 2>/dev/null && echo reached || echo blocked; done; ping -c 1 -W 2 $peers_gw >/dev/null && echo gateway; nslookup $1-srv >/dev/null 2>&1 && echo names" | tr '\n' ' '
  }
  eq network-icc-off-blocks-peers "blocked blocked gateway names " peers cs-icc-off
  eq network-icc-on-reaches-peers "reached reached gateway names " peers cs-icc-on
  $D network create cs-ep >/dev/null
  ep() { $D inspect -f "{{json (index .NetworkSettings.Networks \"cs-ep\").DriverOpts}} {{json (index .NetworkSettings.Networks \"cs-ep\").Aliases}}" "$1"; }
  named cs-ep-opts
  named cs-ep-plain
  named cs-ep-created
  $D run -d --name cs-ep-opts "$I" sleep 300 >/dev/null
  $D run -d --name cs-ep-plain "$I" sleep 300 >/dev/null
  $D run -d --name cs-ep-created --network cs-ep "$I" sleep 300 >/dev/null
  $D network connect --driver-opt com.example.a=1 --driver-opt com.example.b=2 --alias al1 cs-ep cs-ep-opts
  $D network connect cs-ep cs-ep-plain
  eq network-connect-driver-opts '{"com.example.a":"1","com.example.b":"2"} ["al1"]' ep cs-ep-opts
  eq network-connect-without-options '{} []' ep cs-ep-plain
  eq network-create-endpoint-null 'null null' ep cs-ep-created
  $D network create cs-ep1 >/dev/null
  named cs-ep-one
  $D run -d --name cs-ep-one --network cs-ep1 "$I" sleep 300 >/dev/null
  ep_id=$($D inspect -f '{{(index .NetworkSettings.Networks "cs-ep1").EndpointID}}' cs-ep-one | cut -c1-12)
  fails network-rm-in-use-names-endpoints "Error response from daemon: error while removing network: network cs-ep1 has active endpoints (name:\"cs-ep-one\" id:\"$ep_id\")" $D network rm cs-ep1
  eq network-rm-in-use-status 403 curl -sS --unix-socket "$SOCK" -o /dev/null -w '%{http_code}' -X DELETE http://engine/v1.47/networks/cs-ep1
  cleanup
  for n in cs-icc-off cs-icc-on cs-ep cs-ep1; do $D network rm "$n" >/dev/null 2>&1; done

  section "network endpoint options"
  # com.docker.network.endpoint.ifname names the container's interface, at
  # create and at connect; an interface without one gets eth and the lowest
  # number no other has. com.docker.network.endpoint.sysctls are written for
  # the interface, named IFNAME in them, before it comes up; the engine
  # refuses one that names no interface, and an interface whose name or
  # sysctl the kernel refuses fails the start or the connect in its words.
  # The create request's DriverOpts stay with its endpoint.
  for n in cs-epo cs-epo2 cs-epo3; do $D network rm "$n" >/dev/null 2>&1; done
  for n in cs-epo cs-epo2 cs-epo3; do $D network create "$n" >/dev/null; done
  IFN=com.docker.network.endpoint.ifname
  SYS=com.docker.network.endpoint.sysctls
  ifs() { $D exec "$1" sh -c 'ls /sys/class/net | tr "\n" " "'; }
  eq endpoint-ifname-run "bonding_masters lo web0 |default web0" $D run --rm --network "name=cs-epo,driver-opt=$IFN=web0" "$I" sh -c 'ls /sys/class/net | tr "\n" " "; echo; ip route | awk "/^default/ {print \$1, \$5}"'
  eq endpoint-sysctl-run 1 $D run --rm --network "name=cs-epo,driver-opt=$SYS=net.ipv4.conf.IFNAME.log_martians=1" "$I" cat /proc/sys/net/ipv4/conf/eth0/log_martians
  eq endpoint-ifname-and-sysctls "1 1" $D run --rm --network "name=cs-epo,\"driver-opt=$SYS=net.ipv4.conf.IFNAME.log_martians=1,net.ipv4.conf.IFNAME.forwarding=1\",driver-opt=$IFN=web1" "$I" sh -c 'echo $(cat /proc/sys/net/ipv4/conf/web1/log_martians /proc/sys/net/ipv4/conf/web1/forwarding)'
  eq endpoint-sysctl-dots 500 $D run --rm --network "name=cs-epo,driver-opt=$SYS=net.ipv4.neigh.IFNAME.retrans_time_ms=500" "$I" cat /proc/sys/net/ipv4/neigh/eth0/retrans_time_ms
  named cs-epo-bad
  fails endpoint-sysctl-refused "Error response from daemon: invalid config for network cs-epo: invalid endpoint settings:|unrecognised network interface sysctl 'net.ipv4.conf.eth0.log_martians=1'; represent 'net.X.Y.ethN.Z=V' as 'net.X.Y.IFNAME.Z=V', 'X' must be 'ipv4', 'ipv6' or 'mpls'" $D create --name cs-epo-bad --network "name=cs-epo,driver-opt=$SYS=net.ipv4.conf.eth0.log_martians=1" "$I" true
  fails endpoint-sysctls-refused-each "invalid endpoint settings:|* unrecognised network interface sysctl 'net.ipv4.conf.eth0.a=1'; represent 'net.X.Y.ethN.Z=V' as 'net.X.Y.IFNAME.Z=V', 'X' must be 'ipv4', 'ipv6' or 'mpls'|* unrecognised network interface sysctl 'foo=2';" $D create --name cs-epo-bad --network "name=cs-epo,\"driver-opt=$SYS=net.ipv4.conf.eth0.a=1,foo=2\"" "$I" true
  fails endpoint-sysctl-missing-fails-start "failed to set up container networking: failed to add interface " $D run --rm --network "name=cs-epo,driver-opt=$SYS=net.ipv4.conf.IFNAME.nosuch=1" "$I" true
  fails endpoint-sysctl-missing-says-which " to sandbox: /proc/sys/net/ipv4/conf/eth0/nosuch is not a sysctl file" $D run --rm --network "name=cs-epo,driver-opt=$SYS=net.ipv4.conf.IFNAME.nosuch=1" "$I" true
  fails endpoint-sysctl-without-value " to sandbox: expected sysctl 'net.ipv4.conf.ifname.log_martians' to have format name=value" $D run --rm --network "name=cs-epo,driver-opt=$SYS=net.ipv4.conf.ifname.log_martians" "$I" true
  fails endpoint-ifname-too-long "\" to \"abcdefghijklmnopq\": numerical result out of range" $D run --rm --network "name=cs-epo,driver-opt=$IFN=abcdefghijklmnopq" "$I" true
  named cs-epo-c
  $D create --name cs-epo-c --network "name=cs-epo,driver-opt=com.example.k=v,driver-opt=$IFN=web0" "$I" sleep 300 >/dev/null
  eq endpoint-create-driver-opts-kept '{"com.docker.network.endpoint.ifname":"web0","com.example.k":"v"}' $D inspect -f '{{json (index .NetworkSettings.Networks "cs-epo").DriverOpts}}' cs-epo-c
  $D start cs-epo-c >/dev/null
  $D network connect --driver-opt "$IFN=web1" cs-epo2 cs-epo-c
  eq endpoint-connect-ifname "bonding_masters lo web0 web1 " ifs cs-epo-c
  fails endpoint-connect-ifname-taken "\" to \"web1\": file exists" $D network connect --driver-opt "$IFN=web1" cs-epo3 cs-epo-c
  $D network connect cs-epo3 cs-epo-c >/dev/null 2>&1
  eq endpoint-lowest-free-eth "eth0" $D exec cs-epo-c sh -c 'ls /sys/class/net | grep ^eth | tr "\n" " " | sed "s/ $//"'
  $D restart -t 0 cs-epo-c >/dev/null
  eq endpoint-names-kept-on-restart "bonding_masters eth0 lo web0 web1 " ifs cs-epo-c
  $D network disconnect cs-epo2 cs-epo-c
  $D network connect --driver-opt "$SYS=net.ipv4.conf.ifname.log_martians=1" cs-epo2 cs-epo-c
  eq endpoint-connect-sysctl 1 $D exec cs-epo-c cat /proc/sys/net/ipv4/conf/eth1/log_martians
  $D network disconnect cs-epo2 cs-epo-c
  fails endpoint-connect-sysctl-missing " to sandbox: /proc/sys/net/ipv4/conf/eth1/nosuch is not a sysctl file" $D network connect --driver-opt "$SYS=net.ipv4.conf.IFNAME.nosuch=1" cs-epo2 cs-epo-c
  eq endpoint-connect-failed-not-kept "cs-epo cs-epo3 " $D inspect -f '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}' cs-epo-c
  fails endpoint-connect-sysctl-refused "Error response from daemon: invalid endpoint settings:|unrecognised network interface sysctl 'net.ipv4.conf.eth1.x=1';" $D network connect --driver-opt "$SYS=net.ipv4.conf.eth1.x=1" cs-epo2 cs-epo-c
  named cs-epo-s
  $D create --name cs-epo-s --network "name=cs-epo,driver-opt=$IFN=dup" "$I" sleep 300 >/dev/null
  $D network connect --driver-opt "$IFN=up0" cs-epo2 cs-epo-s
  $D start cs-epo-s >/dev/null
  eq endpoint-ifname-connected-while-stopped "bonding_masters dup lo up0 " ifs cs-epo-s
  $D rm -f cs-epo-s >/dev/null
  $D create --name cs-epo-s --network "name=cs-epo,driver-opt=$IFN=dup" "$I" sleep 300 >/dev/null
  $D network connect --driver-opt "$IFN=dup" cs-epo2 cs-epo-s
  taken=$(capture $D start cs-epo-s)
  eq endpoint-ifname-taken-start-status 1 echo "$?"
  has endpoint-ifname-taken-fails-start "failed to set up container networking: failed to add interface " printf '%s' "$taken"
  has endpoint-ifname-taken-start-says-which "\" to \"dup\": file exists" printf '%s' "$taken"
  # Numbers freed by a disconnect are given again, and each network keeps
  # its own interface.
  named cs-epo-g
  $D run -d --name cs-epo-g "$I" sleep 300 >/dev/null
  $D network connect cs-epo cs-epo-g
  $D network connect cs-epo2 cs-epo-g
  $D network disconnect cs-epo cs-epo-g
  $D network connect cs-epo3 cs-epo-g
  gap_ip=$($D inspect -f '{{(index .NetworkSettings.Networks "cs-epo3").IPAddress}}' cs-epo-g)
  eq endpoint-freed-number-given-again "eth0 eth1 eth2 |$gap_ip" $D exec cs-epo-g sh -c 'ls /sys/class/net | grep ^eth | tr "\n" " "; echo; ip -4 -o addr show eth1 | awk "{print \$4}" | cut -d/ -f1'
  $D network disconnect cs-epo2 cs-epo-g
  eq endpoint-disconnect-after-gap "eth0 eth1 " $D exec cs-epo-g sh -c 'ls /sys/class/net | grep ^eth | tr "\n" " "'
  cleanup
  for n in cs-epo cs-epo2 cs-epo3; do $D network rm "$n" >/dev/null 2>&1; done

  section "network bridge options"
  # The bridge driver's documented options, by their effect: the bridge's
  # name on the engine host, its containers' interface prefix, the address
  # ports publish on, no masquerade beyond the engine host, a bridge
  # without an IPv4 address, and an isolated network without a gateway.
  # The gateway modes and trusted interfaces that open containers to other
  # machines are refused on ctrs, where nothing routes to them.
  BO=com.docker.network.bridge
  for n in cs-bo-name cs-bo-dup cs-bo-masq cs-bo-nat cs-bo-bind cs-bo-inh cs-bo-iso cs-bo-iso6 cs-bo-pfx cs-bo-plain cs-bo-open; do $D network rm "$n" >/dev/null 2>&1; done
  $D network create -o "$BO.name=cs-br-name" cs-bo-name >/dev/null
  named cs-bo-on-name
  $D run -d --name cs-bo-on-name --network cs-bo-name "$I" sleep 300 >/dev/null
  bo_gw=$($D network inspect -f '{{(index .IPAM.Config 0).Gateway}}' cs-bo-name)
  bo_len=$($D network inspect -f '{{(index .IPAM.Config 0).Subnet}}' cs-bo-name | cut -d/ -f2)
  eq bridge-name-on-host "cs-br-name $bo_gw/$bo_len" $D run --rm --network host "$I" sh -c 'echo $(ip -o -4 addr show cs-br-name | awk "{print \$2, \$4}")'
  eq bridge-name-shown '{"com.docker.network.bridge.name":"cs-br-name"}' $D network inspect -f '{{json .Options}}' cs-bo-name
  fails bridge-name-taken "(cs-br-name): networks have same bridge name" $D network create -o "$BO.name=cs-br-name" cs-bo-dup
  fails bridge-name-too-long "numerical result out of range" $D network create -o "$BO.name=cs-br-abcdefghij" cs-bo-dup
  $D network create -o "$BO.enable_ip_masquerade=false" cs-bo-masq >/dev/null
  $D network create cs-bo-nat >/dev/null
  beyond() { $D run --rm --network "$1" "$I" sh -c 'wget -q -T 5 -O /dev/null http://public.ecr.aws/ 2>/dev/null && echo reached || echo unreachable'; }
  eq bridge-masquerade-off-stays-in unreachable beyond cs-bo-masq
  eq bridge-masquerade-on-goes-out reached beyond cs-bo-nat
  $D network create -o "$BO.host_binding_ipv4=127.0.0.1" cs-bo-bind >/dev/null
  bo_port=$(python3 "$here/lib/compat_buildx.py" free-port) || exit 1
  named cs-bo-bound
  named cs-bo-any
  $D run -d --name cs-bo-bound --network cs-bo-bind -p "$bo_port:80" "$I" sleep 300 >/dev/null
  $D run -d --name cs-bo-any --network cs-bo-bind -p 80 "$I" sleep 300 >/dev/null
  eq bridge-host-binding-port "80/tcp -> 127.0.0.1:$bo_port" $D port cs-bo-bound
  eq bridge-host-binding-inspect '{"80/tcp":[{"HostIp":"127.0.0.1","HostPort":"'"$bo_port"'"}]} {"80/tcp":[{"HostIp":"","HostPort":"'"$bo_port"'"}]}' $D inspect -f '{{json .NetworkSettings.Ports}} {{json .HostConfig.PortBindings}}' cs-bo-bound
  matches bridge-host-binding-ephemeral '^80/tcp -> 127\.0\.0\.1:[0-9]+$' $D port cs-bo-any
  named cs-bo-every
  $D run -d --name cs-bo-every --network cs-bo-bind -p "0.0.0.0::80" "$I" sleep 300 >/dev/null
  matches bridge-host-binding-explicit-kept '^80/tcp -> 0\.0\.0\.0:[0-9]+' $D port cs-bo-every
  $D network create -o "$BO.inhibit_ipv4=true" -o "$BO.name=cs-br-inh" cs-bo-inh >/dev/null
  named cs-bo-inh1
  named cs-bo-inh2
  $D run -d --name cs-bo-inh1 --network cs-bo-inh "$I" sleep 300 >/dev/null
  $D run -d --name cs-bo-inh2 --network cs-bo-inh "$I" sleep 300 >/dev/null
  inh_gw=$($D network inspect -f '{{(index .IPAM.Config 0).Gateway}}' cs-bo-inh)
  eq bridge-inhibit-no-address "none" $D run --rm --network host "$I" sh -c 'a=$(ip -o -4 addr show cs-br-inh); echo ${a:-none}'
  eq bridge-inhibit-gateway-kept "$inh_gw $inh_gw" $D inspect -f "{{(index .NetworkSettings.Networks \"cs-bo-inh\").Gateway}} $($D exec cs-bo-inh1 sh -c "ip route | awk '/^default/ {print \$3}'")" cs-bo-inh1
  eq bridge-inhibit-peers-not-gateway "peer|names|nogateway" $D exec cs-bo-inh1 sh -c "ping -c 1 -W 2 cs-bo-inh2 >/dev/null && echo peer; nslookup cs-bo-inh2 >/dev/null 2>&1 && echo names; ping -c 1 -W 2 $inh_gw >/dev/null && echo gateway || echo nogateway" 
  fails bridge-isolated-needs-internal "gateway mode 'isolated' can only be used for an internal network" $D network create -o "$BO.gateway_mode_ipv4=isolated" cs-bo-iso
  $D network create --internal -o "$BO.gateway_mode_ipv4=isolated" cs-bo-iso >/dev/null
  iso_subnet=$($D network inspect -f '{{(index .IPAM.Config 0).Subnet}}' cs-bo-iso)
  eq bridge-isolated-no-gateway "[{\"Subnet\":\"$iso_subnet\"}]" $D network inspect -f '{{json .IPAM.Config}}' cs-bo-iso
  named cs-bo-iso1
  named cs-bo-iso2
  $D run -d --name cs-bo-iso1 --network cs-bo-iso "$I" sleep 300 >/dev/null
  $D run -d --name cs-bo-iso2 --network cs-bo-iso "$I" sleep 300 >/dev/null
  iso_net=${iso_subnet%/*}
  iso_first=${iso_net%.*}.$((${iso_net##*.} + 1))
  eq bridge-isolated-endpoint "\"\" \"$iso_first\"" $D inspect -f '{{json (index .NetworkSettings.Networks "cs-bo-iso").Gateway}} {{json (index .NetworkSettings.Networks "cs-bo-iso").IPAddress}}' cs-bo-iso1
  eq bridge-isolated-peers "noroute|peer|names" $D exec cs-bo-iso1 sh -c 'ip route | grep -q ^default && echo route || echo noroute; ping -c 1 -W 2 cs-bo-iso2 >/dev/null && echo peer; nslookup cs-bo-iso2 >/dev/null 2>&1 && echo names'
  $D network create --ipv6 --internal -o "$BO.gateway_mode_ipv6=isolated" cs-bo-iso6 >/dev/null
  eq bridge-isolated6-ipv4-gateway-only 1 sh -c "$D network inspect -f '{{json .IPAM.Config}}' cs-bo-iso6 | grep -o Gateway | wc -l | tr -d ' '"
  named cs-bo-iso61
  named cs-bo-iso62
  $D run -d --name cs-bo-iso61 --network cs-bo-iso6 "$I" sleep 300 >/dev/null
  $D run -d --name cs-bo-iso62 --network cs-bo-iso6 "$I" sleep 300 >/dev/null
  eq bridge-isolated6-endpoint '""' $D inspect -f '{{json (index .NetworkSettings.Networks "cs-bo-iso6").IPv6Gateway}}' cs-bo-iso61
  eq bridge-isolated6-peers "0|peer6" $D exec cs-bo-iso61 sh -c 'ip -6 route | grep -c ^default; ping -6 -c 1 -W 2 cs-bo-iso62 >/dev/null && echo peer6'
  $D network create -o com.docker.network.container_iface_prefix=cs cs-bo-pfx >/dev/null
  $D network create cs-bo-plain >/dev/null
  named cs-bo-pfx1
  $D run -d --name cs-bo-pfx1 --network cs-bo-pfx "$I" sleep 300 >/dev/null
  $D network connect cs-bo-plain cs-bo-pfx1
  eq bridge-iface-prefix "bonding_masters cs0 eth0 lo |cs0" $D exec cs-bo-pfx1 sh -c 'ls /sys/class/net | tr "\n" " "; echo; ip route | awk "/^default/ {print \$5}"'
  for opt in "$BO.gateway_mode_ipv4=routed" "$BO.gateway_mode_ipv4=nat-unprotected" "$BO.trusted_host_interfaces=eth0"; do
    if [ "$ENGINE" = Ctrs ]; then
      fails "bridge-refused-${opt#"$BO".}" "ctrs does not support network option $opt: nothing outside the engine can route to its containers' addresses" $D network create -o "$opt" cs-bo-open
    else
      eq "bridge-refused-${opt#"$BO".}" "${opt#*=}" sh -c "$D network create -o '$opt' cs-bo-open >/dev/null && $D network inspect -f '{{index .Options \"${opt%%=*}\"}}' cs-bo-open"
    fi
    $D network rm cs-bo-open >/dev/null 2>&1
  done
  fails bridge-host-ipv4-parsed "failed to parse com.docker.network.host_ipv4 value: bogus (nil ip)" $D network create -o com.docker.network.host_ipv4=bogus cs-bo-open
  fails bridge-host-ipv6-parsed "failed to parse com.docker.network.host_ipv6 value: bogus (nil ip)" $D network create -o com.docker.network.host_ipv6=bogus cs-bo-open
  for opt in com.docker.network.host_ipv4=10.9.9.9 com.docker.network.host_ipv6=fd00::1; do
    if [ "$ENGINE" = Ctrs ]; then
      fails "bridge-refused-${opt#com.docker.network.}" "ctrs does not support network option $opt: a network's outgoing traffic leaves from the engine host's own address" $D network create -o "$opt" cs-bo-open
    else
      eq "bridge-refused-${opt#com.docker.network.}" "${opt#*=}" sh -c "$D network create -o '$opt' cs-bo-open >/dev/null && $D network inspect -f '{{index .Options \"${opt%%=*}\"}}' cs-bo-open"
    fi
    $D network rm cs-bo-open >/dev/null 2>&1
  done
  cleanup
  for n in cs-bo-name cs-bo-dup cs-bo-masq cs-bo-nat cs-bo-bind cs-bo-inh cs-bo-iso cs-bo-iso6 cs-bo-pfx cs-bo-plain cs-bo-open; do $D network rm "$n" >/dev/null 2>&1; done

  section "networks at start"
  # A network that is not there fails the start, not the create, so the CLI
  # does not take it for a missing image and pull. Every network is
  # connected before the program runs; an extra one whose interface fails
  # fails the start and leaves the container, and a missing one stays.
  # Docker connects user-defined networks in Go map order, so either may
  # be eth0.
  for n in cs-ns-a cs-ns-b cs-ns-c cs-ns-later; do $D network rm "$n" >/dev/null 2>&1; done
  $D network create cs-ns-a >/dev/null
  $D network create cs-ns-b >/dev/null
  start_status() { curl -sS --unix-socket "$SOCK" -w ' %{http_code}' -X POST "http://engine/v1.47/containers/$1/start"; }
  shown='{{.State.Status}} {{.State.ExitCode}} {{.State.Error}}'
  nets_of="{{range \$k, \$v := .NetworkSettings.Networks}}{{\$k}} {{end}}"
  named cs-ns-run
  eq network-missing-run "docker: Error response from daemon: failed to set up container networking: network cs-ns-nope not found||Run 'docker run --help' for more information|125" sh -c "$D run --name cs-ns-run --network cs-ns-nope $I true 2>&1; echo \$?"
  eq network-missing-run-state "created 128 failed to set up container networking: network cs-ns-nope not found" $D inspect -f "$shown" cs-ns-run
  named cs-ns-later
  eq network-missing-create "cs-ns-later" sh -c "$D create --name cs-ns-later --network cs-ns-later $I true >/dev/null && $D inspect -f '{{.HostConfig.NetworkMode}}' cs-ns-later"
  fails network-missing-fails-start "Error response from daemon: failed to set up container networking: network cs-ns-later not found" $D start cs-ns-later
  matches network-missing-start-status '^[{]"message":"failed to set up container networking: .*network cs-ns-later not found"[}][|]? 404$' start_status cs-ns-later
  $D network create cs-ns-later >/dev/null
  eq network-missing-made-later "exited 0 " sh -c "$D start -a cs-ns-later && $D inspect -f '$shown' cs-ns-later"
  ifs='ls /sys/class/net | tr "\n" " "'
  named cs-ns-both
  $D create --name cs-ns-both --network cs-ns-a "$I" sh -c "$ifs" >/dev/null
  $D network connect cs-ns-b cs-ns-both
  eq network-extra-before-program "bonding_masters eth0 eth1 lo " $D start -a cs-ns-both
  named cs-ns-bad
  $D create --name cs-ns-bad --network cs-ns-a "$I" sh -c "echo ran; $ifs" >/dev/null
  $D network connect --driver-opt com.docker.network.endpoint.sysctls=net.ipv4.conf.IFNAME.nope=1 cs-ns-b cs-ns-bad
  bad=$(capture $D start cs-ns-bad)
  eq network-extra-fails-start-status 1 echo "$?"
  has network-extra-fails-start "Error response from daemon: failed to set up container networking: failed to add interface " printf '%s' "$bad"
  matches network-extra-fails-start-says-why ' to sandbox: /proc/sys/net/ipv4/conf/eth[01]/nope is not a sysctl file' printf '%s' "$bad"
  eq network-extra-failed-state "created 128 0001-01-01T00:00:00Z" $D inspect -f '{{.State.Status}} {{.State.ExitCode}} {{.State.StartedAt}}' cs-ns-bad
  eq network-extra-program-not-run "" $D logs cs-ns-bad
  eq network-extra-failed-leaves "cs-ns-a " $D inspect -f "$nets_of" cs-ns-bad
  eq network-extra-next-start-without-it "ran|bonding_masters eth0 lo |exited 0 cs-ns-a " sh -c "$D start -a cs-ns-bad && echo && $D inspect -f '{{.State.Status}} {{.State.ExitCode}} $nets_of' cs-ns-bad"
  named cs-ns-gone
  $D create --name cs-ns-gone --network cs-ns-a "$I" true >/dev/null
  $D network create cs-ns-c >/dev/null
  $D network connect cs-ns-c cs-ns-gone
  $D network rm cs-ns-c >/dev/null
  fails network-extra-missing-fails-start "Error response from daemon: failed to set up container networking: network cs-ns-c not found" $D start cs-ns-gone
  eq network-extra-missing-stays "created 128 cs-ns-a cs-ns-c " $D inspect -f "{{.State.Status}} {{.State.ExitCode}} $nets_of" cs-ns-gone
  # A start that fails takes back the names it gave each network's DNS,
  # whichever step failed.
  named cs-ns-probe
  $D run -d --name cs-ns-probe --network cs-ns-a "$I" sleep 300 >/dev/null
  named cs-ns-noexec
  $D run --name cs-ns-noexec --network cs-ns-a --network-alias cs-ns-noexec-alias "$I" /nope >/dev/null 2>&1
  named cs-ns-nosysctl
  $D run --name cs-ns-nosysctl --network cs-ns-a --sysctl net.ipv4.conf.all.nope=1 "$I" true >/dev/null 2>&1
  named cs-ns-extra-noexec
  $D create --name cs-ns-extra-noexec --network cs-ns-b "$I" /nope >/dev/null
  $D network connect cs-ns-a cs-ns-extra-noexec
  $D start cs-ns-extra-noexec >/dev/null 2>&1
  resolved() { for n in "$@"; do if $D exec cs-ns-probe nslookup "$n" >/dev/null 2>&1; then printf '%s ' "$n"; else printf 'no-%s ' "$n"; fi; done; }
  eq failed-start-names-gone "cs-ns-probe no-cs-ns-noexec no-cs-ns-noexec-alias no-cs-ns-nosysctl no-cs-ns-extra-noexec " resolved cs-ns-probe cs-ns-noexec cs-ns-noexec-alias cs-ns-nosysctl cs-ns-extra-noexec
  # runc refuses a net.* sysctl in the engine host's network namespace when
  # the container starts, so the create succeeds and it stays created.
  named cs-ns-host-sysctl
  $D create --name cs-ns-host-sysctl --network host --sysctl net.core.somaxconn=1024 "$I" true >/dev/null 2>&1
  host_sysctl_start() { printf '%s|' "$(start_said cs-ns-host-sysctl)"; $D inspect -f '{{.State.Status}} {{.State.ExitCode}}' cs-ns-host-sysctl; }
  eq host-network-sysctl-fails-start '500 {"message":"failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: sysctl \"net.core.somaxconn\" not allowed in host network namespace"}|created 128' host_sysctl_start
  cleanup
  for n in cs-ns-a cs-ns-b cs-ns-c cs-ns-later; do $D network rm "$n" >/dev/null 2>&1; done

  section "interface sysctls"
  # moby's handleSysctlBC, for API 1.47 and older: a top-level sysctl of
  # eth0 moves to the first endpoint's sysctls, ahead of its own, with
  # Docker's warning; one of another interface, or for an endpoint
  # NetworkMode does not name, is refused.
  api_create() { api POST "/containers/create?name=$1" "$2"; }
  moved='Migrated sysctl \"net.ipv4.conf.eth0.log_martians\" to DriverOpts{\"com.docker.network.endpoint.sysctls\":\"net.ipv4.conf.IFNAME.log_martians=1\"}.'
  sysctl_body() { printf '{"Image":"%s","Cmd":["cat","/proc/sys/net/ipv4/conf/eth0/log_martians"],"HostConfig":{%s"Sysctls":{%s}}%s}' "$I" "$1" "$2" "$3"; }
  named cs-sy-a
  has sysctl-eth0-moved-warns "$moved" api_create cs-sy-a "$(sysctl_body '' '"net.ipv4.conf.eth0.log_martians":"1","net.ipv4.ip_unprivileged_port_start":"80"' '')"
  eq sysctl-eth0-moved-and-applied '{"net.ipv4.ip_unprivileged_port_start":"80"} {"com.docker.network.endpoint.sysctls":"net.ipv4.conf.IFNAME.log_martians=1"}|1' sh -c "$D inspect -f '{{json .HostConfig.Sysctls}} {{json .NetworkSettings.Networks.bridge.DriverOpts}}' cs-sy-a && $D start -a cs-sy-a"
  named cs-sy-b
  api_create cs-sy-b "$(sysctl_body '"NetworkMode":"bridge",' '"net.ipv4.conf.eth0.log_martians":"1"' ',"NetworkingConfig":{"EndpointsConfig":{"bridge":{"DriverOpts":{"com.docker.network.endpoint.sysctls":"net.ipv4.conf.IFNAME.forwarding=0"}}}}')" >/dev/null
  eq sysctl-eth0-ahead-of-endpoints 'null {"com.docker.network.endpoint.sysctls":"net.ipv4.conf.IFNAME.log_martians=1,net.ipv4.conf.IFNAME.forwarding=0"}' $D inspect -f '{{json .HostConfig.Sysctls}} {{json .NetworkSettings.Networks.bridge.DriverOpts}}' cs-sy-b
  named cs-sy-c
  has sysctl-eth1-refused "unable to determine network endpoint for sysctl net.ipv4.conf.eth1.log_martians, use driver option 'com.docker.network.endpoint.sysctls' to set per-interface sysctls" api_create cs-sy-c "$(sysctl_body '' '"net.ipv4.conf.eth1.log_martians":"1"' '')"
  has sysctl-endpoint-unnamed-refused "unable to find a network for sysctl net.ipv4.conf.eth0.log_martians: HostConfig.NetworkMode must match the identity of a network in NetworkSettings.Networks" api_create cs-sy-c "$(sysctl_body '"NetworkMode":"bridge",' '"net.ipv4.conf.eth0.log_martians":"1"' ',"NetworkingConfig":{"EndpointsConfig":{"other":{}}}')"
  eq sysctl-eth0-cli-warns "WARNING: Migrated sysctl \"net.ipv4.conf.eth0.log_martians\" to DriverOpts{\"com.docker.network.endpoint.sysctls\":\"net.ipv4.conf.IFNAME.log_martians=1\"}.|1" env DOCKER_API_VERSION=1.47 $D run --rm --sysctl net.ipv4.conf.eth0.log_martians=1 "$I" cat /proc/sys/net/ipv4/conf/eth0/log_martians
  cleanup
fi

if want transfer; then
  section "pull and push"
  # A registry with a password on the engine itself, so its images are
  # localhost:PORT/cs/... on both engines. A pull that fails before the
  # registry names the image fails the request; a push names the
  # repository first, then fails in the stream.
  reg=$(mktemp -d "$TMPDIR/compat-reg.XXXXXX") || exit 1
  port=$(awk 'BEGIN { srand(); print 20000 + int(rand() * 20000) }')
  R=localhost:$port/cs
  setup_pull public.ecr.aws/docker/library/httpd:2.4-alpine || exit 1
  setup_pull public.ecr.aws/docker/library/registry:2 || exit 1
  $D run --rm public.ecr.aws/docker/library/httpd:2.4-alpine htpasswd -Bbn cs cspass >"$reg/htpasswd"
  named cs-reg
  $D run -d --name cs-reg -p "127.0.0.1:$port:5000" -v "$reg:/auth:ro" -e REGISTRY_AUTH=htpasswd -e REGISTRY_AUTH_HTPASSWD_REALM=cs -e REGISTRY_AUTH_HTPASSWD_PATH=/auth/htpasswd public.ecr.aws/docker/library/registry:2 >/dev/null
  for _ in $(seq 50); do
    $D logs cs-reg 2>&1 | grep -q 'listening on' && break
    sleep 0.2
  done
  auth() { printf '%s' "$1" | base64 | tr -d '\n'; }
  for c in good:cs:cspass wrong:cs:nope none:x:y; do
    mkdir -p "$reg/${c%%:*}"
    host=localhost:$port
    [ "${c%%:*}" = none ] && host=other.invalid
    printf '{"auths":{"%s":{"auth":"%s"}}}' "$host" "$(auth "${c#*:}")" >"$reg/${c%%:*}/config.json"
  done
  A="$D --config $reg/good"
  N="$D --config $reg/none"
  X="$D --config $reg/wrong"
  # The command's output with digests, layer ids and sizes as D, L and N; its status.
  norm() {
    norm_out=$("$@" 2>&1)
    norm_status=$?
    printf '%s\n' "$norm_out" | sed -E 's/sha256:[0-9a-f]{64}/D/g; s/^[0-9a-f]{12}: /L: /; s/size: [0-9]+/size: N/'
    return "$norm_status"
  }
  # fails_as NAME WANT COMMAND... : the command fails and its joined output is WANT.
  fails_as() {
    fails_as_name=$1 fails_as_want=$2
    shift 2
    fails_as_got=$(capture "$@")
    fails_as_status=$?
    if [ "$fails_as_status" != 0 ] && [ "$fails_as_got" = "$fails_as_want" ]; then pass; else fail "$fails_as_name" "failure with: $fails_as_want" "exit $fails_as_status: $fails_as_got"; fi
  }
  pull_status() { curl -sS --unix-socket "$SOCK" -o /dev/null -w '%{http_code}' -X POST -H "X-Registry-Auth: $(auth "{\"username\":\"$1\",\"password\":\"$2\"}")" "http://engine/v1.47/images/create?fromImage=$R/app&tag=$3"; }
  $A tag "$I" "$R/app:1"
  $A tag "$I" "$R/app:2"
  note="| Info -> Not all multiplatform-content is present and only the available single-platform image was pushed|         D -> D"
  eq push-single-platform "The push refers to repository [$R/app]|L: Pushed|1: digest: D size: N|$note" norm $A push "$R/app:1"
  eq push-single-platform-aux '{"manifestPushedInsteadOfIndex": true, "originalIndex": "index", "selectedManifest": "manifest"}' sh -c "curl -sS --unix-socket '$SOCK' -X POST -H 'X-Registry-Auth: $(auth '{"username":"cs","password":"cspass"}')' 'http://engine/v1.47/images/$R/app/push?tag=1' | python3 -c '
import json, sys
for line in sys.stdin:
    aux = json.loads(line).get(\"aux\")
    if aux:
        kinds = {k: (\"index\" if \"index\" in v[\"mediaType\"] else \"manifest\") if isinstance(v, dict) else v for k, v in aux.items()}
        print(json.dumps(kinds, sort_keys=True))
'"
  eq push-all-tags-without-latest "The push refers to repository [$R/app]|L: Layer already exists|1: digest: D size: N|L: Layer already exists|2: digest: D size: N|$note|$note" norm $A push -a "$R/app"
  # The registry lists tags in its directory's order, which ext4 takes from a seed of each new disk.
  pushed_tags=$($D exec cs-reg wget -qO- --header "Authorization: Basic $(auth cs:cspass)" http://127.0.0.1:5000/v2/cs/app/tags/list 2>&1) || pushed_tags="exit $?: $pushed_tags"
  case $pushed_tags in
    '{"name":"cs/app","tags":["1","2"]}' | '{"name":"cs/app","tags":["2","1"]}') pass ;;
    *) fail push-all-tags-pushed '{"name":"cs/app","tags":["1","2"]} in either order' "$pushed_tags" ;;
  esac
  fails_as push-missing-tag "The push refers to repository [$R/app]|tag does not exist: $R/app:nosuch" $A push "$R/app:nosuch"
  fails_as push-all-tags-none "The push refers to repository [$R/none]|An image does not exist locally with the tag: $R/none" $A push -a "$R/none"
  fails_as push-no-credentials "The push refers to repository [$R/app]|L: Unavailable|push access denied, repository does not exist or may require authorization: authorization failed: no basic auth credentials" norm $N push "$R/app:2"
  fails_as pull-missing-tag "Error response from daemon: failed to resolve reference \"$R/app:nosuch\": $R/app:nosuch: not found" $A pull "$R/app:nosuch"
  # A registry's /v2/ turning a login down is moby's 500 in loginV2's words.
  eq login-refused "500 {\"message\":\"login attempt to http://localhost:$port/v2/ failed with status: 401 Unauthorized\"}" said POST /auth "{\"username\":\"cs\",\"password\":\"nope\",\"serveraddress\":\"localhost:$port\"}"
  eq login-accepted '200 {"Status":"Login Succeeded"}' said POST /auth "{\"username\":\"cs\",\"password\":\"cspass\",\"serveraddress\":\"localhost:$port\"}"
  eq pull-missing-tag-status 404 pull_status cs cspass nosuch
  fails_as pull-missing-repository "Error response from daemon: failed to resolve reference \"$R/nosuch:1\": $R/nosuch:1: not found" $A pull "$R/nosuch:1"
  fails_as pull-no-credentials "Error response from daemon: failed to resolve reference \"$R/app:1\": pull access denied, repository does not exist or may require authorization: authorization failed: no basic auth credentials" $N pull "$R/app:1"
  eq pull-no-credentials-status 500 pull_status "" "" 1
  fails_as pull-wrong-credentials "Error response from daemon: unknown: failed to resolve reference \"$R/app:1\": unexpected status from HEAD request to http://localhost:$port/v2/cs/app/manifests/1: 401 Unauthorized" $X pull "$R/app:1"
  eq pull-wrong-credentials-status 500 pull_status cs nope 1
  # The push left the platform's manifest where the tag had the index: the
  # first pull moves the name, the second finds it where it is.
  eq pull-moved-target "1: Pulling from cs/app|Digest: D|Status: Downloaded newer image for $R/app:1|$R/app:1" norm $A pull "$R/app:1"
  eq pull-unchanged-is-up-to-date "1: Pulling from cs/app|Digest: D|Status: Image is up to date for $R/app:1|$R/app:1" norm $A pull "$R/app:1"
  # A pull shows each layer as Docker 29's containerd store does: none of
  # the leading ones it has unpacked, and each other one downloaded, then
  # unpacked, all before the digest.
  named cs-layers
  $D run --name cs-layers "$I" sh -c 'echo layer > /layer'
  $D commit cs-layers "$R/layers:1" >/dev/null
  $A push -q "$R/layers:1" >/dev/null
  $D rmi "$R/layers:1" >/dev/null
  pull_lines() {
    pull_lines_out=$(curl -sS --unix-socket "$SOCK" -X POST -H "X-Registry-Auth: $(auth '{"username":"cs","password":"cspass"}')" "http://engine/v1.47/images/create?fromImage=$R/layers&tag=1") || return 1
    printf '%s\n' "$pull_lines_out" | python3 "$H/pull_progress.py"
  }
  eq pull-progress-layer-lines 'L: Pulling fs layer {}>Download complete {"hidecounts": true}>Pull complete {"hidecounts": true}|1: Pulling from cs/layers|Digest: D|Status: Downloaded newer image for '"$R/layers:1" pull_lines
  # Content keeps the repositories it was pulled from and pushed to, by
  # host without the port, as containerd labels it, and a save names them.
  named cs-src
  $D run --name cs-src "$I" sh -c 'echo source > /source'
  $D commit cs-src "$R/source:1" >/dev/null
  $A push -q "$R/source:1" >/dev/null
  $D rmi "$R/source:1" >/dev/null
  $A pull -q "$R/source:1" >/dev/null
  $D tag "$R/source:1" compat-source:1
  sources() {
    $D save -o "$TMPDIR/cs-source.tar" "$1" || return 1
    sources_index=$(tar -xOf "$TMPDIR/cs-source.tar" index.json) || return 1
    rm -f "$TMPDIR/cs-source.tar"
    printf '%s' "$sources_index" | grep -oE '"containerd\.io/distribution\.source\.[^"]*":"[^"]*"'
  }
  eq save-pulled-source '"containerd.io/distribution.source.localhost":"cs/source"' sources "$R/source:1"
  eq save-tag-keeps-source '"containerd.io/distribution.source.localhost":"cs/source"' sources compat-source:1
  # A pull's root is written as its descriptor came, with no config.digest;
  # Docker writes one only where BuildKit's exporter put it.
  annotation_keys() {
    $D save -o "$TMPDIR/cs-source.tar" "$1" || return 1
    annotation_index=$(tar -xOf "$TMPDIR/cs-source.tar" index.json) || return 1
    rm -f "$TMPDIR/cs-source.tar"
    printf '%s' "$annotation_index" | python3 -c 'import json, sys; print(",".join(sorted(json.load(sys.stdin)["manifests"][0]["annotations"])))'
  }
  eq save-pulled-annotations "containerd.io/distribution.source.localhost,io.containerd.image.name,org.opencontainers.image.ref.name" annotation_keys "$R/source:1"
  $D tag "$R/source:1" "$R/copy:1"
  $A push -q "$R/copy:1" >/dev/null
  eq save-pushed-source '"containerd.io/distribution.source.localhost":"cs/copy,cs/source"' sources "$R/source:1"
  # moby's pull asks the registry for the referrers of the attestation it
  # fetches (the referrers API, else the sha256-HEX tag), keeps cosign
  # signatures and sigstore bundles, and docker save lists each after the
  # image's root, by digest, with its subject.
  signed=$($D run --rm -i --network container:cs-reg "$PY" python3 - localhost:5000 cs/signed 1 "$($D version --format '{{.Server.Arch}}')" cs cspass <"$H/referrers.py")
  $A pull -q "$R/signed:1" >/dev/null
  eq save-pulled-referrers "$(printf '%s' "$signed" | tr '\n' '|')" sh -c "$D save '$R/signed:1' | python3 '$H/tar_members.py' referrers"
  # A load keeps each referrer its index.json lists with its subject.
  $D save -o "$TMPDIR/cs-signed.tar" "$R/signed:1"
  $D rmi "$R/signed:1" >/dev/null
  $D load -q -i "$TMPDIR/cs-signed.tar" >/dev/null
  rm -f "$TMPDIR/cs-signed.tar"
  eq load-keeps-referrers "$(printf '%s' "$signed" | tr '\n' '|')" sh -c "$D save '$R/signed:1' | python3 '$H/tar_members.py' referrers"
  cleanup
  $D rmi "$R/app:1" "$R/app:2" "$R/layers:1" "$R/source:1" "$R/copy:1" "$R/signed:1" compat-source:1 >/dev/null 2>&1
  rm -r "$reg"

  section "history and save"
  # History sizes are what each layer takes unpacked, as the snapshotter
  # measures it: the image's unpacked size, and a commit's layer the
  # container's SizeRw. A save is an OCI layout as Docker's containerd
  # store writes it.
  tm="$H/tar_members.py"
  history_sizes() { api GET "/images/$1/history" | python3 -c 'import json, sys; print(" ".join(str(h["Size"]) for h in json.load(sys.stdin)))'; }
  unpacked=$(api GET "/images/json?manifests=1&filters=%7B%22reference%22%3A%5B%22$I%22%5D%7D" | grep -oE '"Unpacked":[1-9][0-9]*' | cut -d: -f2)
  eq history-size-unpacked "0 $unpacked" history_sizes "$I"
  layout="d 755 octal blobs/|d 755 octal blobs/sha256/|f 444 octal blobs/sha256/*|f 644 octal index.json|f 644 octal manifest.json|f 444 octal oci-layout|index.json schemaVersion,mediaType,manifests mediaType,digest,size,annotations|manifest.json Config,RepoTags,Layers"
  named cs-hist
  $D run --name cs-hist "$I" sh -c 'dd if=/dev/zero of=/big bs=1024 count=300 2>/dev/null'
  rw=$($D inspect -s -f '{{.SizeRw}}' cs-hist)
  $D commit cs-hist compat-hist:1 >/dev/null
  eq history-size-commit-layer "$rw 0 $unpacked" history_sizes compat-hist:1
  # A commit's layer is gzipped. A commit and an import are each the
  # manifest Docker's containerd store makes for them, as moby serializes
  # each: their save is the full layout naming it, and RepoDigests name it.
  saved_root() { $D save "$1" | python3 "$tm" root; }
  root_digest() { $D save "$1" | python3 "$tm" digest; }
  oci_layer=application/vnd.oci.image.layer.v1.tar+gzip
  eq commit-layer-gzipped "gzip|gzip" sh -c "$D save compat-hist:1 | python3 '$tm' layers | cut -d' ' -f1"
  eq save-commit-layout "$layout" sh -c "$D save compat-hist:1 | python3 '$tm' layout"
  eq save-commit-root "application/vnd.oci.image.manifest.v1+json mediaType,schemaVersion,config,layers indented application/vnd.oci.image.config.v1+json $oci_layer,$oci_layer" saved_root compat-hist:1
  eq commit-repo-digest "compat-hist@$(root_digest compat-hist:1)" $D image inspect -f '{{join .RepoDigests ","}}' compat-hist:1
  $D rmi compat-hist:1 >/dev/null
  python3 "$tm" write >"$TMPDIR/cs-saved-import.tar"
  $D import "$TMPDIR/cs-saved-import.tar" compat-saved:imported >/dev/null
  rm -f "$TMPDIR/cs-saved-import.tar"
  eq save-import-layout "$layout" sh -c "$D save compat-saved:imported | python3 '$tm' layout"
  eq save-import-root "application/vnd.oci.image.manifest.v1+json schemaVersion,mediaType,config,layers compact application/vnd.oci.image.config.v1+json $oci_layer" saved_root compat-saved:imported
  eq import-repo-digest "compat-saved@$(root_digest compat-saved:imported)" $D image inspect -f '{{join .RepoDigests ","}}' compat-saved:imported
  $D rmi compat-saved:imported >/dev/null
  eq save-layout "$layout" sh -c "$D save $I | python3 '$tm' layout"
  # BuildKit's exporter names the config of a manifest it makes, and the
  # save writes it.
  built_ctx=$(mktemp -d "$TMPDIR/compat-built.XXXXXX") || exit 1
  printf 'FROM %s\nRUN echo built > /built\n' "$I" >"$built_ctx/Dockerfile"
  $D build -q --provenance=false -t compat-saved:built "$built_ctx" >/dev/null 2>&1
  eq save-built-annotations "config.digest,io.containerd.image.name,org.opencontainers.image.ref.name" annotation_keys compat-saved:built
  # dockerd's BuildKit exports Docker media types unless attestations need
  # OCI ones, and its attestation manifest is an image manifest, not an
  # artifact.
  docker_layer=application/vnd.docker.image.rootfs.diff.tar.gzip
  eq save-built-root "application/vnd.docker.distribution.manifest.v2+json schemaVersion,mediaType,config,layers indented application/vnd.docker.container.image.v1+json $docker_layer,$docker_layer" saved_root compat-saved:built
  $D build -q -t compat-saved:attested "$built_ctx" >/dev/null 2>&1
  oci_child="application/vnd.oci.image.manifest.v1+json application/vnd.oci.image.config.v1+json"
  eq save-attested-root "application/vnd.oci.image.index.v1+json schemaVersion,mediaType,manifests indented $oci_child,$oci_child" saved_root compat-saved:attested
  $D rmi compat-saved:built compat-saved:attested >/dev/null 2>&1
  rm -r "$built_ctx"
  cleanup
fi

if want top; then
  section "top and its ps arguments"
  # dockerd runs the engine host's procps ps with ps_args split on spaces
  # and -q with the container's PIDs (again without -q when ps refuses
  # that), then keeps the container's rows; a thread row ("-" for its PID)
  # stays with the process before it. A shim between the engine host and
  # the container's first process, or none, changes no row checked here.
  named cs-top
  $D run -d --name cs-top "$PY" sh -c 'python3 -c "import threading,time;[threading.Thread(target=time.sleep,args=(3600,)).start() for _ in (1,2)];time.sleep(3600)" & su -s /bin/sh nobody -c "sleep 3600" & exec sleep 3600' >/dev/null
  top_of() { top_of_args=$1; shift; api GET "/containers/cs-top/top?ps_args=$top_of_args" | python3 "$H/top_columns.py" "$@"; }
  for _ in $(seq 50); do [ "$(top_of -eLf LWP | wc -l)" -ge 5 ] && break; sleep 0.2; done
  eq top-aux-titles "USER PID %CPU %MEM VSZ RSS TTY STAT START TIME COMMAND" top_of aux titles
  eq top-o-columns "sleep 0|python3 0|sleep 65534" top_of -o%20pid,comm,uid COMMAND UID
  top_count() { top_of "$1" "$2" | grep -c -- "$3"; }
  top_thread_rows() { top_of m PID STAT | grep '^- '; }
  eq top-threads-listed 3 top_count -eLf CMD '^python3 '
  eq top-thread-rows-follow "- Ss|- Sl|- Sl|- Sl|- S" top_thread_rows
  has top-forest-marks-children '\_ python3 -c' top_of axf COMMAND
  has top-forest-marks-su '\_ sleep 3600' top_of axf COMMAND
  top_cli_commands() { $D top cs-top -o pid,comm | awk '{ print $NF }'; }
  eq top-cli-ps-args "COMMAND|sleep|python3|sleep" top_cli_commands
  fails top-cli-needs-a-pid "Error response from daemon: Couldn't find PID field in ps output" $D top cs-top -o comm
  eq top-unknown-option '500 {"message":"ps: error: unknown gnu long option"}' said GET '/containers/cs-top/top?ps_args=--bogus'
  eq top-split-on-each-space '500 {"message":"ps: error: garbage option"}' said GET '/containers/cs-top/top?ps_args=aux%20%20'
  eq top-nothing-listed '500 {"message":"ps: exit status 1"}' said GET '/containers/cs-top/top?ps_args=-u%2099999'
  eq top-no-pid-title '500 {"message":"Couldn'"'"'t find PID field in ps output"}' said GET '/containers/cs-top/top?ps_args=h'
  eq top-pid-heading-refused '500 {"message":"specifying \"ppid=PID\" is not allowed"}' said GET '/containers/cs-top/top?ps_args=-o%20ppid%3DPID'
  eq top-fields-past-the-pid '500 {"message":"Unexpected pid '"'"'-c'"'"': strconv.Atoi: parsing \"-c\": invalid syntax"}' said GET '/containers/cs-top/top?ps_args=-o%20args,pid'
  sleep 1
  top_since=$(date +%s)
  $D top cs-top >/dev/null
  eq top-event "top" $D events --since "$top_since" --until "$(($(date +%s) + 1))" --filter container=cs-top --filter event=top --format '{{.Action}}'
fi

if want events; then
  section "events"
  # `until` alone replays the kept events up to it, as moby's
  # loadBufferedEvents does with no `since`.
  until_name=cs-ev-until-$$
  $D create --name "$until_name" "$I" >/dev/null
  $D rm "$until_name" >/dev/null
  sleep 1.1
  until_actions() { curl -sS --max-time 10 --unix-socket "$SOCK" "http://engine/v1.47/events?until=$(date +%s)&filters=%7B%22container%22%3A%5B%22$until_name%22%5D%7D" | sed -n 's/.*"Action":"\([a-z]*\)".*/\1/p'; }
  eq events-until-replays "create|destroy" until_actions
  # Each case's events, in order, for the containers and networks it
  # names: `trace NAME COMMAND...` runs the command, then prints them.
  # Docker logs `stop` and `die` from two goroutines in either order, so
  # `trace_unstopped` leaves `stop` out.
  trace_since=
  trace_begin() {
    sleep 1
    trace_since=$(date +%s)
  }
  trace_end() {
    sleep 1
    $D events --since "$trace_since" --until "$(($(date +%s) + 1))" --format '{{json .}}' | python3 "$H/event_sequence.py" "$@"
  }
  # Docker connects a container's networks, and disconnects them, in no set
  # order: `trace_end_endpoint_sets` puts each run of connects, and of
  # disconnects, in name order, so the set of them is what is compared.
  trace_end_endpoint_sets() { trace_end "$@" | awk -f "$H/endpoint_runs.awk"; }
  for n in cs-ev-net cs-ev-n1 cs-ev-n2 cs-ev-pruned; do $D network rm "$n" >/dev/null 2>&1; done
  named cs-ev-rm
  trace_begin
  $D run --rm --name cs-ev-rm "$I" true >/dev/null
  eq events-run-rm "container [create] cs-ev-rm|container [attach] cs-ev-rm|network [connect] bridge container=cs-ev-rm type=bridge|container [start] cs-ev-rm|network [disconnect] bridge container=cs-ev-rm type=bridge|container [die] cs-ev-rm exitCode=0 execDuration|container [destroy] cs-ev-rm" trace_end cs-ev-rm
  named cs-ev-start
  trace_begin
  $D create --name cs-ev-start "$I" true >/dev/null
  $D start -a cs-ev-start >/dev/null
  $D rm cs-ev-start >/dev/null
  eq events-start-attached "container [create] cs-ev-start|container [attach] cs-ev-start|network [connect] bridge container=cs-ev-start type=bridge|container [start] cs-ev-start|network [disconnect] bridge container=cs-ev-start type=bridge|container [die] cs-ev-start exitCode=0 execDuration|container [destroy] cs-ev-start" trace_end cs-ev-start
  named cs-ev-life
  trace_begin
  $D run -d --name cs-ev-life "$I" sleep 300 >/dev/null
  $D kill cs-ev-life >/dev/null
  $D start cs-ev-life >/dev/null
  $D restart -t 1 cs-ev-life >/dev/null
  $D rm -f cs-ev-life >/dev/null
  life=$(trace_end cs-ev-life stop)
  stops=$(trace_end cs-ev-life | grep -c '\[stop\]')
  conn='network [connect] bridge container=cs-ev-life type=bridge'
  disc='network [disconnect] bridge container=cs-ev-life type=bridge'
  died='container [die] cs-ev-life exitCode=137 execDuration'
  eq events-lifecycle "container [create] cs-ev-life|$conn|container [start] cs-ev-life|container [kill] cs-ev-life signal=9|$disc|$died|$conn|container [start] cs-ev-life|container [kill] cs-ev-life signal=15|container [kill] cs-ev-life signal=9|$disc|$died|$conn|container [start] cs-ev-life|container [restart] cs-ev-life|container [kill] cs-ev-life signal=9|$disc|$died|container [destroy] cs-ev-life" printf '%s' "$life"
  eq events-restart-stops-once "1" printf '%s' "$stops"
  named cs-ev-net-c
  trace_begin
  $D network create cs-ev-net >/dev/null
  $D run -d --name cs-ev-net-c --network cs-ev-net "$I" sleep 300 >/dev/null
  $D network connect bridge cs-ev-net-c
  $D network disconnect bridge cs-ev-net-c
  $D rm -f cs-ev-net-c >/dev/null
  $D network rm cs-ev-net >/dev/null
  eq events-network "network [create] cs-ev-net type=bridge|container [create] cs-ev-net-c|network [connect] cs-ev-net container=cs-ev-net-c type=bridge|container [start] cs-ev-net-c|network [connect] bridge container=cs-ev-net-c type=bridge|network [disconnect] bridge container=cs-ev-net-c type=bridge|container [kill] cs-ev-net-c signal=9|network [disconnect] cs-ev-net container=cs-ev-net-c type=bridge|container [die] cs-ev-net-c exitCode=137 execDuration|container [destroy] cs-ev-net-c|network [destroy] cs-ev-net type=bridge" trace_end cs-ev-net
  named cs-ev-stopped
  trace_begin
  $D network create cs-ev-n1 >/dev/null
  $D network create cs-ev-n2 >/dev/null
  $D create --name cs-ev-stopped --network cs-ev-n1 "$I" true >/dev/null
  $D network connect cs-ev-n2 cs-ev-stopped
  $D start cs-ev-stopped >/dev/null
  $D wait cs-ev-stopped >/dev/null
  $D network disconnect cs-ev-n2 cs-ev-stopped
  $D rm cs-ev-stopped >/dev/null
  $D network rm cs-ev-n1 cs-ev-n2 >/dev/null
  eq events-network-stopped "network [create] cs-ev-n1 type=bridge|network [create] cs-ev-n2 type=bridge|container [create] cs-ev-stopped|network [connect] cs-ev-n1 container=cs-ev-stopped type=bridge|network [connect] cs-ev-n2 container=cs-ev-stopped type=bridge|container [start] cs-ev-stopped|network [disconnect] cs-ev-n1 container=cs-ev-stopped type=bridge|network [disconnect] cs-ev-n2 container=cs-ev-stopped type=bridge|container [die] cs-ev-stopped exitCode=0 execDuration|container [destroy] cs-ev-stopped|network [destroy] cs-ev-n1 type=bridge|network [destroy] cs-ev-n2 type=bridge" trace_end_endpoint_sets cs-ev-
  named cs-ev-none
  named cs-ev-host
  named cs-ev-donor
  named cs-ev-joined
  trace_begin
  $D run --rm --network none --name cs-ev-none "$I" true >/dev/null
  $D run --rm --network host --name cs-ev-host "$I" true >/dev/null
  $D run -d --name cs-ev-donor "$I" sleep 300 >/dev/null
  $D run --rm --network container:cs-ev-donor --name cs-ev-joined "$I" true >/dev/null
  eq events-network-modes "container [create] cs-ev-none|container [attach] cs-ev-none|network [connect] none container=cs-ev-none type=null|container [start] cs-ev-none|network [disconnect] none container=cs-ev-none type=null|container [die] cs-ev-none exitCode=0 execDuration|container [destroy] cs-ev-none|container [create] cs-ev-host|container [attach] cs-ev-host|network [connect] host container=cs-ev-host type=host|container [start] cs-ev-host|network [disconnect] host container=cs-ev-host type=host|container [die] cs-ev-host exitCode=0 execDuration|container [destroy] cs-ev-host|container [create] cs-ev-donor|network [connect] bridge container=cs-ev-donor type=bridge|container [start] cs-ev-donor|container [create] cs-ev-joined|container [attach] cs-ev-joined|container [start] cs-ev-joined|container [die] cs-ev-joined exitCode=0 execDuration|container [destroy] cs-ev-joined" trace_end cs-ev-
  named cs-ev-fail
  trace_begin
  $D run --name cs-ev-fail "$I" /nope >/dev/null 2>&1
  $D rm cs-ev-fail >/dev/null
  eq events-failed-start "container [create] cs-ev-fail|container [attach] cs-ev-fail|network [disconnect] bridge container=cs-ev-fail type=bridge|container [destroy] cs-ev-fail" trace_end cs-ev-fail
  named cs-ev-policy
  trace_begin
  $D run -d --name cs-ev-policy --restart on-failure:1 "$I" sh -c 'exit 1' >/dev/null
  for _ in $(seq 20); do
    dies=$($D events --since "$trace_since" --until "$(($(date +%s) + 1))" --filter container=cs-ev-policy --filter event=die --format x | wc -l | tr -d ' ')
    [ "$dies" -ge 2 ] && break
  done
  $D rm -f cs-ev-policy >/dev/null
  conn='network [connect] bridge container=cs-ev-policy type=bridge'
  disc='network [disconnect] bridge container=cs-ev-policy type=bridge'
  eq events-restart-policy "container [create] cs-ev-policy|$conn|container [start] cs-ev-policy|$disc|container [die] cs-ev-policy exitCode=1 execDuration|$conn|container [start] cs-ev-policy|$disc|container [die] cs-ev-policy exitCode=1 execDuration|container [destroy] cs-ev-policy" trace_end cs-ev-policy
  named cs-ev-attach
  trace_begin
  $D run -d --name cs-ev-attach "$I" sh -c 'sleep 2; echo bye' >/dev/null
  $D attach --no-stdin cs-ev-attach >/dev/null
  $D rm cs-ev-attach >/dev/null
  eq events-attach-running "container [create] cs-ev-attach|network [connect] bridge container=cs-ev-attach type=bridge|container [start] cs-ev-attach|container [attach] cs-ev-attach|network [disconnect] bridge container=cs-ev-attach type=bridge|container [die] cs-ev-attach exitCode=0 execDuration|container [destroy] cs-ev-attach" trace_end cs-ev-attach
  named cs-ev-x
  named cs-ev-y
  trace_begin
  $D run -d --name cs-ev-x "$I" sleep 300 >/dev/null
  $D exec cs-ev-x echo hi >/dev/null
  $D exec cs-ev-x /nope >/dev/null 2>&1
  $D rename cs-ev-x cs-ev-y
  $D rm -f cs-ev-y >/dev/null
  eq events-exec-rename "container [create] cs-ev-x|network [connect] bridge container=cs-ev-y type=bridge|container [start] cs-ev-x|container [exec_create: echo hi] cs-ev-x|container [exec_start: echo hi] cs-ev-x|container [exec_die] cs-ev-x exitCode=0|container [exec_create: /nope ] cs-ev-x|container [exec_start: /nope ] cs-ev-x|container [rename] cs-ev-y oldName=/cs-ev-x|container [kill] cs-ev-y signal=9|network [disconnect] bridge container=cs-ev-y type=bridge|container [die] cs-ev-y exitCode=137 execDuration|container [destroy] cs-ev-y" trace_end cs-ev-
  named cs-ev-pc
  trace_begin
  $D network create --label compat.ev=1 cs-ev-pruned >/dev/null
  $D network prune -f --filter label=compat.ev=1 >/dev/null
  $D create --label compat.ev=1 --name cs-ev-pc "$I" true >/dev/null
  $D container prune -f --filter label=compat.ev=1 >/dev/null
  eq events-prune "network [create] cs-ev-pruned type=bridge|network [destroy] cs-ev-pruned type=bridge|network [prune]  reclaimed|container [create] cs-ev-pc|container [destroy] cs-ev-pc|container [prune]  reclaimed" trace_end cs-ev-
  # A container mounts its volumes before its networks connect and
  # unmounts them after they let it go; binds and tmpfs have no events.
  # Docker mounts several volumes in no set order, so each case has one.
  $D volume rm -f cs-ev-vol >/dev/null 2>&1
  $D volume create cs-ev-vol >/dev/null
  named cs-ev-vrm
  trace_begin
  $D run --rm --name cs-ev-vrm -v cs-ev-vol:/data:ro -v "$TMPDIR:/bind:ro" --tmpfs /t "$I" true
  bridge='network [connect] bridge container=cs-ev-vrm type=bridge'
  eq events-volume-run-rm "container [create] cs-ev-vrm|container [attach] cs-ev-vrm|volume [mount] cs-ev-vol container=cs-ev-vrm destination=/data driver=local propagation= read/write=false|$bridge|container [start] cs-ev-vrm|network [disconnect] bridge container=cs-ev-vrm type=bridge|volume [unmount] cs-ev-vol container=cs-ev-vrm driver=local|container [die] cs-ev-vrm exitCode=0 execDuration|container [destroy] cs-ev-vrm" trace_end cs-ev-vrm
  named cs-ev-vanon
  trace_begin
  $D run --rm --name cs-ev-vanon -v /anon "$I" true
  eq events-volume-anonymous-rm "volume [create] <anonymous> driver=local|container [create] cs-ev-vanon|container [attach] cs-ev-vanon|volume [mount] <anonymous> container=cs-ev-vanon destination=/anon driver=local propagation= read/write=true|network [connect] bridge container=cs-ev-vanon type=bridge|container [start] cs-ev-vanon|network [disconnect] bridge container=cs-ev-vanon type=bridge|volume [unmount] <anonymous> container=cs-ev-vanon driver=local|container [die] cs-ev-vanon exitCode=0 execDuration|volume [destroy] <anonymous> driver=local|container [destroy] cs-ev-vanon" trace_end cs-ev-vanon
  named cs-ev-vlife
  trace_begin
  $D run -d --name cs-ev-vlife -v cs-ev-vol:/data "$I" sleep 300 >/dev/null
  $D kill cs-ev-vlife >/dev/null
  $D start cs-ev-vlife >/dev/null
  $D rm -f cs-ev-vlife >/dev/null
  mount='volume [mount] cs-ev-vol container=cs-ev-vlife destination=/data driver=local propagation= read/write=true'
  unmount='volume [unmount] cs-ev-vol container=cs-ev-vlife driver=local'
  conn='network [connect] bridge container=cs-ev-vlife type=bridge'
  disc='network [disconnect] bridge container=cs-ev-vlife type=bridge'
  died='container [die] cs-ev-vlife exitCode=137 execDuration'
  eq events-volume-lifecycle "container [create] cs-ev-vlife|$mount|$conn|container [start] cs-ev-vlife|container [kill] cs-ev-vlife signal=9|$disc|$unmount|$died|$mount|$conn|container [start] cs-ev-vlife|container [kill] cs-ev-vlife signal=9|$disc|$unmount|$died|container [destroy] cs-ev-vlife" trace_end cs-ev-vlife
  named cs-ev-vfail
  trace_begin
  $D run --name cs-ev-vfail -v cs-ev-vol:/data "$I" /nope >/dev/null 2>&1
  $D rm cs-ev-vfail >/dev/null
  eq events-volume-failed-start "container [create] cs-ev-vfail|container [attach] cs-ev-vfail|volume [mount] cs-ev-vol container=cs-ev-vfail destination=/data driver=local propagation= read/write=true|network [disconnect] bridge container=cs-ev-vfail type=bridge|volume [unmount] cs-ev-vol container=cs-ev-vfail driver=local|container [destroy] cs-ev-vfail" trace_end cs-ev-vfail
  cleanup
  $D volume rm -f cs-ev-vol >/dev/null 2>&1
  for n in cs-ev-net cs-ev-n1 cs-ev-n2 cs-ev-pruned; do $D network rm "$n" >/dev/null 2>&1; done
fi

if want api; then
  section "API versions"
  # Docker 29 serves API 1.40 to 1.54, refusing others in its version
  # middleware's words, and below 1.24 in plain text, as Go's http.Error
  # writes it.
  eq api-version-maximum "1.54 1.40" $D version --format '{{.Server.APIVersion}} {{.Server.MinAPIVersion}}'
  eq api-version-too-new '400 {"message":"client version 1.55 is too new. Maximum supported API version is 1.54"}' said_at 1.55 GET /version
  eq api-version-too-old '400 {"message":"client version 1.39 is too old. Minimum supported API version is 1.40, please upgrade your client to a newer version"}' said_at 1.39 GET /version
  eq api-version-too-old-ping '400 {"message":"client version 1.24 is too old. Minimum supported API version is 1.40, please upgrade your client to a newer version"}' said_at 1.24 GET /_ping
  eq api-version-too-old-plain "400|Content-Type: text/plain; charset=utf-8|X-Content-Type-Options: nosniff" heard 1.23 /version Content-Type X-Content-Type-Options
  eq api-version-too-old-plain-body "400 client version 1.23 is too old. Minimum supported API version is 1.40, please upgrade your client to a newer version" said_at 1.23 GET /version
  eq api-version-oldest-served "200 OK" said_at 1.40 GET /_ping
  # Each API version's own request and response, as Docker 29.5.2 serves
  # it at that version and the ones before (moby's api/docs/CHANGELOG.md).
  # A successful answer's part, through json_get.py: got V PATH MODE [KEY...],
  # posted V PATH JSON MODE [KEY...]; an answer that is not 2xx fails.
  got() {
    got_v=$1 got_path=$2
    shift 2
    got_body=$(curl -fsS --unix-socket "$SOCK" "http://engine/v$got_v$got_path") || return 1
    printf '%s' "$got_body" | python3 "$H/json_get.py" "$@"
  }
  posted() {
    posted_v=$1 posted_path=$2 posted_body=$3
    shift 3
    posted_body=$(curl -fsS --unix-socket "$SOCK" -X POST -H 'Content-Type: application/json' -d "$posted_body" "http://engine/v$posted_v$posted_path") || return 1
    printf '%s' "$posted_body" | python3 "$H/json_get.py" "$@"
  }
  status_at() { said_at "$@" | cut -d' ' -f1; }
  first_keys() {
    first_keys_got=$(got "$2" "$3" keys) || return 1
    printf '%s\n' "$first_keys_got" | cut -d, -f"1-$1"
  }
  urlq() { python3 "$H/url_quote.py" "$1"; }
  ARCH=$($D version --format '{{.Server.Arch}}')
  HERE=$(urlq "{\"os\":\"linux\",\"architecture\":\"$ARCH\"}")
  NOWHERE=$(urlq '{"os":"linux","architecture":"mips64"}')
  for n in cs-api-bridge cs-api-user cs-api-mac47 cs-api-mac52 cs-api-pb cs-api-pb51 cs-api-vd47 cs-api-vd48 cs-api-gw cs-api-cm-1.53 cs-api-cm-1.54 cs-api-ev cs-api-log cs-api-binds cs-api-binds-api; do named "$n"; done
  $D network rm cs-api-net cs-api-v4-1.47 cs-api-v4-1.48 >/dev/null 2>&1
  $D volume rm -f cs-api-vd cs-api-bv >/dev/null 2>&1
  $D network create --subnet 10.249.7.0/24 cs-api-net >/dev/null
  $D run -d --name cs-api-bridge "$I" sleep 300 >/dev/null
  $D run -d --name cs-api-user --network cs-api-net "$I" sleep 300 >/dev/null

  # Container inspect: written from moby's struct, in its field order,
  # except before 1.52 for one on the default bridge (or given a MAC),
  # whose old top-level fields moby merges in through a map, keys sorted.
  eq api-inspect-field-order-1.52 "Id,Created,Path,Args" first_keys 4 1.52 /containers/cs-api-bridge/json
  eq api-inspect-sorted-on-bridge-1.51 "AppArmorProfile,Args,Config,Created" first_keys 4 1.51 /containers/cs-api-bridge/json
  eq api-inspect-field-order-off-bridge-1.51 "Id,Created,Path,Args" first_keys 4 1.51 /containers/cs-api-user/json
  eq api-inspect-bridge-fields-1.51 yes got 1.51 /containers/cs-api-bridge/json has NetworkSettings IPAddress
  eq api-inspect-bridge-fields-gone-1.52 no got 1.52 /containers/cs-api-bridge/json has NetworkSettings IPAddress
  eq api-inspect-bridge-fields-off-bridge-1.51 no got 1.51 /containers/cs-api-user/json has NetworkSettings IPAddress
  storage() { got "$1" /containers/cs-api-bridge/json value Storage; got "$1" /containers/cs-api-bridge/json value GraphDriver; }
  eq api-inspect-storage-1.52 '{"RootFS":{"Snapshot":{"Name":"overlayfs"}}}|<absent>' storage 1.52
  eq api-inspect-graph-driver-1.51 '<absent>|{"Data":null,"Name":"overlayfs"}' storage 1.51
  eq api-inspect-no-manifest-descriptor-1.47 no got 1.47 /containers/cs-api-bridge/json has ImageManifestDescriptor
  eq api-inspect-manifest-descriptor-1.48 '"application/vnd.oci.image.manifest.v1+json"' got 1.48 /containers/cs-api-bridge/json value ImageManifestDescriptor mediaType
  # HostConfig.Binds and VolumesFrom as the request gave them (null for none,
  # [] when the request sent an empty list); the host files and sandbox of a
  # container that has not started are empty on both engines.
  posted 1.54 "/containers/create?name=cs-api-binds" "{\"Image\":\"$I\",\"Cmd\":[\"true\"],\"HostConfig\":{\"Binds\":[\"cs-api-bv:/bv\",\"/tmp:/t:ro\"],\"VolumesFrom\":[\"cs-api-bridge:ro\"]}}" has Id >/dev/null
  eq api-inspect-binds '["cs-api-bv:/bv","/tmp:/t:ro"]' got 1.54 /containers/cs-api-binds/json value HostConfig Binds
  eq api-inspect-volumes-from '["cs-api-bridge:ro"]' got 1.54 /containers/cs-api-binds/json value HostConfig VolumesFrom
  binds_of() { got 1.54 "/containers/$1/json" value HostConfig Binds; got 1.54 "/containers/$1/json" value HostConfig VolumesFrom; }
  eq api-inspect-no-binds "null|null" binds_of cs-api-user
  posted 1.54 "/containers/create?name=cs-api-binds-api" "{\"Image\":\"$I\",\"HostConfig\":{\"Binds\":[],\"VolumesFrom\":[]}}" has Id >/dev/null
  eq api-inspect-empty-binds "[]|[]" binds_of cs-api-binds-api
  unstarted_paths() { for k in ResolvConfPath HostnamePath HostsPath; do got 1.54 /containers/cs-api-binds/json value "$k"; done; got 1.54 /containers/cs-api-binds/json value NetworkSettings SandboxID; got 1.54 /containers/cs-api-binds/json value NetworkSettings SandboxKey; }
  eq api-inspect-unstarted-host-files '""|""|""|""|""' unstarted_paths
  eq api-inspect-gw-priority 0 got 1.47 /containers/cs-api-bridge/json value NetworkSettings Networks bridge GwPriority
  BRIDGE_ROW="/containers/json?filters=$(urlq '{"name":["cs-api-bridge"]}')"
  eq api-list-manifest-descriptor-1.48 '"application/vnd.oci.image.manifest.v1+json"' got 1.48 "$BRIDGE_ROW" value 0 ImageManifestDescriptor mediaType
  eq api-list-no-health-1.51 no got 1.51 "$BRIDGE_ROW" has 0 Health
  eq api-list-health-1.52 '{"Status":"none","FailingStreak":0}' got 1.52 "$BRIDGE_ROW" value 0 Health
  row_keys() {
    row_keys_got=$(got 1.47 "$BRIDGE_ROW" keys 0) || return 1
    printf '%s\n' "$row_keys_got" | cut -d, -f1-4
  }
  eq api-list-field-order "Id,Names,Image,ImageID" row_keys
  # Container create: the container-wide MAC address is migrated with a
  # warning before 1.52 and ignored from it; an interface's sysctl at the
  # top level is refused from 1.48; a port without bindings gets one, with
  # a warning from 1.52; a container-wide volume driver warns from 1.48;
  # an image mount needs 1.48; GwPriority is not read before 1.48.
  mac="02:42:ac:11:00:99"
  eq api-create-mac-warning-1.47 '["The container-wide MacAddress field is now deprecated. It should be specified in EndpointsConfig instead."]' posted 1.47 '/containers/create?name=cs-api-mac47' "{\"Image\":\"$I\",\"Cmd\":[\"sleep\",\"300\"],\"MacAddress\":\"$mac\"}" value Warnings
  eq api-inspect-desired-mac-1.47 "\"$mac\"" got 1.47 /containers/cs-api-mac47/json value Config MacAddress
  started_mac() {
    $D start "$1" >/dev/null || return 1
    $D inspect -f '{{.NetworkSettings.Networks.bridge.MacAddress}}' "$1"
  }
  eq api-create-mac-applied-1.47 "$mac" started_mac cs-api-mac47
  eq api-create-mac-quiet-1.52 '[]' posted 1.52 '/containers/create?name=cs-api-mac52' "{\"Image\":\"$I\",\"Cmd\":[\"sleep\",\"300\"],\"MacAddress\":\"$mac\"}" value Warnings
  mac_given() {
    mac_given_got=$(started_mac "$1") || return 1
    if [ "$mac_given_got" = "$mac" ]; then echo given; else echo other; fi
  }
  eq api-create-mac-ignored-1.52 other mac_given cs-api-mac52
  eq api-create-mac-mismatch-1.47 '400 {"message":"the container-wide MAC address must match the endpoint-specific MAC address for the main network, or be left empty"}' said_at 1.47 POST /containers/create "{\"Image\":\"$I\",\"MacAddress\":\"$mac\",\"NetworkingConfig\":{\"EndpointsConfig\":{\"bridge\":{\"MacAddress\":\"02:42:ac:11:00:98\"}}}}"
  sysctl_body="{\"Image\":\"$I\",\"HostConfig\":{\"Sysctls\":{\"net.ipv4.conf.eth0.log_martians\":\"1\"}}}"
  has api-create-eth0-sysctl-refused-1.48 '500 {"message":"interface specific sysctl setting \"net.ipv4.conf.eth0.log_martians\" must be supplied using driver option' said_at 1.48 POST /containers/create "$sysctl_body"
  eq api-create-unbound-ports-warning-1.52 '["Following container port(s) have an empty list of port-bindings: 80/tcp. Such bindings will be discarded in a future version."]' posted 1.52 '/containers/create?name=cs-api-pb' "{\"Image\":\"$I\",\"ExposedPorts\":{\"80/tcp\":{}},\"HostConfig\":{\"PortBindings\":{\"80/tcp\":[]}}}" value Warnings
  eq api-create-unbound-ports-quiet-1.51 '[]' posted 1.51 '/containers/create?name=cs-api-pb51' "{\"Image\":\"$I\",\"ExposedPorts\":{\"80/tcp\":{}},\"HostConfig\":{\"PortBindings\":{\"80/tcp\":[]}}}" value Warnings
  eq api-create-unbound-ports-bound '{"80/tcp":[{"HostIp":"","HostPort":""}]}' got 1.47 /containers/cs-api-pb51/json value HostConfig PortBindings
  vd_body="{\"Image\":\"$I\",\"HostConfig\":{\"VolumeDriver\":\"local\",\"Mounts\":[{\"Type\":\"volume\",\"Source\":\"cs-api-vd\",\"Target\":\"/x\"}]}}"
  has api-create-volume-driver-warning-1.48 "the container-wide volume-driver configuration is ignored for volumes specified via 'mount'" posted 1.48 '/containers/create?name=cs-api-vd48' "$vd_body" value Warnings
  eq api-create-volume-driver-quiet-1.47 '[]' posted 1.47 '/containers/create?name=cs-api-vd47' "$vd_body" value Warnings
  eq api-create-image-mount-1.47 '400 {"message":"Mount type \"Image\" needs API v1.48 or newer"}' said_at 1.47 POST /containers/create "{\"Image\":\"$I\",\"HostConfig\":{\"Mounts\":[{\"Type\":\"image\",\"Source\":\"$I\",\"Target\":\"/img\"}]}}"
  posted 1.47 '/containers/create?name=cs-api-gw' "{\"Image\":\"$I\",\"NetworkingConfig\":{\"EndpointsConfig\":{\"bridge\":{\"GwPriority\":5}}}}" has Id >/dev/null
  eq api-create-gw-priority-ignored-1.47 0 got 1.54 /containers/cs-api-gw/json value NetworkSettings Networks bridge GwPriority

  # Networks: their IPAM status from 1.52, every allocated address counted
  # (the first, the broadcast, the gateway, each endpoint's); EnableIPv4
  # read from 1.48; an endpoint's MAC applied at connect from 1.54.
  eq api-network-status-1.52 '{"IPAM":{"Subnets":{"10.249.7.0/24":{"IPsInUse":4,"DynamicIPsAvailable":252}}}}' got 1.52 /networks/cs-api-net value Status
  eq api-network-no-status-1.51 no got 1.51 /networks/cs-api-net has Status
  eq api-network-field-order "Name,Id,Created,Scope,Driver" first_keys 5 1.47 /networks/cs-api-net
  NET_ROW="/networks?filters=$(urlq '{"name":["cs-api-net"]}')"
  net_row() { got 1.47 "$NET_ROW" has 0 Containers; got 1.47 "$NET_ROW" has 0 ConfigFrom; }
  eq api-network-list-row "no|yes" net_row
  enable_ipv4() { posted "$1" /networks/create "{\"Name\":\"cs-api-v4-$1\",\"EnableIPv4\":false,\"EnableIPv6\":true}" has Id >/dev/null; got 1.54 "/networks/cs-api-v4-$1" value EnableIPv4; $D network rm "cs-api-v4-$1" >/dev/null 2>&1; }
  eq api-network-enable-ipv4-ignored-1.47 true enable_ipv4 1.47
  eq api-network-enable-ipv4-1.48 false enable_ipv4 1.48
  connected_mac() {
    $D create --name "cs-api-cm-$1" "$I" sleep 300 >/dev/null
    said_at "$1" POST /networks/cs-api-net/connect "{\"Container\":\"cs-api-cm-$1\",\"EndpointConfig\":{\"MacAddress\":\"02:42:ac:11:00:55\"}}" >/dev/null
    $D start "cs-api-cm-$1" >/dev/null || return 1
    connected_mac_got=$($D inspect -f '{{(index .NetworkSettings.Networks "cs-api-net").MacAddress}}' "cs-api-cm-$1") || return 1
    if [ "$connected_mac_got" = 02:42:ac:11:00:55 ]; then echo given; else echo other; fi
  }
  eq api-connect-mac-1.54 given connected_mac 1.54
  eq api-connect-mac-ignored-1.53 other connected_mac 1.53

  # Image list: the Descriptor from 1.48, the containers using it from
  # 1.51 (-1 before), each manifest's Identity when asked from 1.54, and
  # no VirtualSize after 1.43.
  ALPINE="/images/json?filters=$(urlq "{\"reference\":[\"$I\"]}")"
  old_row() { got 1.47 "$ALPINE" has 0 Descriptor; got 1.47 "$ALPINE" has 0 VirtualSize; }
  eq api-images-no-descriptor-1.47 "no|no" old_row
  eq api-images-descriptor-1.48 '"application/vnd.oci.image.index.v1+json"' got 1.48 "$ALPINE" value 0 Descriptor mediaType
  eq api-images-containers-unset-1.50 -1 got 1.50 "$ALPINE" value 0 Containers
  matches api-images-containers-1.51 '^[1-9][0-9]*$' got 1.51 "$ALPINE" value 0 Containers
  eq api-images-identity-needs-manifests-1.54 '400 {"message":"conflicting options: identity requires manifests=1"}' said_at 1.54 GET '/images/json?identity=1'
  eq api-images-identity-ignored-1.53 200 status_at 1.53 GET '/images/json?identity=1'
  # The repositories content was pulled from add up (containerd's
  # distribution.source labels), in Go's map order: another section may
  # pull the same image from a mirror. A loaded image (qualify_release.py
  # --images) has no pull source, and Docker's BuildKit records one only
  # when a build resolves its base from the registry, which ctrs's builder
  # does not (CTRS-242), so $I is pulled again here: the checks then test
  # a pull's identity, not a build's side effect.
  setup_pull "$I" || fail api-images-identity-pull "pull of $I succeeds" "pull failed"
  manifest_identity() {
    manifest_identity_body=$(curl -fsS --unix-socket "$SOCK" "http://engine/v$1$ALPINE&manifests=1&identity=1") || return 1
    printf '%s' "$manifest_identity_body" | python3 "$H/pull_identity.py" "$PULL_HOST/library/alpine"
  }
  eq api-images-manifest-identity-1.54 '[true]' manifest_identity 1.54
  eq api-images-manifest-identity-1.53 '[null]' manifest_identity 1.53

  # Image inspect: the fields its type leaves out when empty, merged in
  # before 1.52 (more of them before 1.50); the Descriptor and manifests
  # from 1.48, a platform from 1.49, the Identity from 1.53.
  IMG="/images/$I/json"
  eq api-image-config-legacy-1.49 false got 1.49 "$IMG" value Config AttachStdin
  eq api-image-config-no-legacy-1.50 no got 1.50 "$IMG" has Config AttachStdin
  eq api-image-config-unset-shown-1.51 null got 1.51 "$IMG" value Config Entrypoint
  eq api-image-config-unset-omitted-1.52 no got 1.52 "$IMG" has Config Entrypoint
  legacy_fields() { for k in Parent Author GraphDriver; do got "$1" "$IMG" has "$k"; done; }
  eq api-image-legacy-fields-1.51 "yes|yes|yes" legacy_fields 1.51
  eq api-image-legacy-fields-gone-1.52 "no|no|no" legacy_fields 1.52
  eq api-image-field-order-1.52 "Id,RepoTags,RepoDigests" first_keys 3 1.52 "$IMG"
  eq api-image-sorted-1.51 "Architecture,Author,Comment" first_keys 3 1.51 "$IMG"
  eq api-image-descriptor-1.48 '"application/vnd.oci.image.index.v1+json"' got 1.48 "$IMG" value Descriptor mediaType
  target_id=$(got 1.48 "$IMG" value Descriptor digest)
  eq api-image-id-target "$target_id" got 1.48 "$IMG" value Id
  eq api-images-id-target "$target_id" got 1.48 "$ALPINE" value 0 Id
  eq api-container-image-target "$target_id" got 1.48 /containers/cs-api-bridge/json value Image
  eq api-containers-image-target "$target_id" got 1.48 "$BRIDGE_ROW" value 0 ImageID
  eq api-image-manifests-1.48 yes got 1.48 "$IMG?manifests=1" has Manifests
  eq api-image-manifests-ignored-1.47 no got 1.47 "$IMG?manifests=1" has Manifests
  inspected_identity() {
    inspected_identity_body=$(curl -fsS --unix-socket "$SOCK" "http://engine/v1.53$IMG") || return 1
    printf '%s' "$inspected_identity_body" | python3 "$H/pull_identity.py" "$PULL_HOST/library/alpine"
  }
  eq api-image-identity-1.53 '[true]' inspected_identity
  eq api-image-no-identity-1.52 no got 1.52 "$IMG" has Identity
  eq api-image-platform-1.49 "\"$ARCH\"" got 1.49 "$IMG?platform=$HERE" value Architecture
  eq api-image-platform-not-provided-1.49 "404 {\"message\":\"image with reference $I was found but does not provide the specified platform (linux/mips64)\"}" said_at 1.49 GET "$IMG?platform=$NOWHERE"
  eq api-image-platform-and-manifests '400 {"message":"conflicting options: manifests and platform options cannot both be set"}' said_at 1.49 GET "$IMG?manifests=1&platform=$HERE"
  eq api-image-platform-unreadable "400 {\"message\":\"failed to parse platform: invalid character 'x' looking for beginning of value\"}" said_at 1.49 GET "$IMG?platform=x"
  eq api-image-platform-ignored-1.48 200 status_at 1.48 GET "$IMG?platform=x"
  eq api-image-inspect-platform-cli "linux/$ARCH" $D image inspect --platform "linux/$ARCH" -f '{{.Os}}/{{.Architecture}}' "$I"
  # History of one platform from 1.48, whose content must be here.
  eq api-history-platform-1.48 200 status_at 1.48 GET "/images/$I/history?platform=$HERE"
  eq api-history-platform-not-provided-1.48 "404 {\"message\":\"image with reference $I was found but does not provide the specified platform (linux/mips64)\"}" said_at 1.48 GET "/images/$I/history?platform=$NOWHERE"
  eq api-history-platform-ignored-1.47 200 status_at 1.47 GET "/images/$I/history?platform=$NOWHERE"
  # Saving several platforms needs 1.52; a remove's platforms are read
  # from 1.50.
  eq api-save-platforms-1.51 '400 {"message":"multiple platform parameters are not supported in this API version; use API version 1.52 or later"}' said_at 1.51 GET "/images/get?names=$I&platform=$HERE&platform=$HERE"
  $D tag "$I" cs-api-rm:1 >/dev/null
  eq api-rmi-platforms-unreadable-1.50 "400 {\"message\":\"failed to parse platform: invalid character 'x' looking for beginning of value\"}" said_at 1.50 DELETE '/images/cs-api-rm:1?platforms=x'
  eq api-rmi-platforms-ignored-1.49 '200 [{"Untagged":"cs-api-rm:1"}]' said_at 1.49 DELETE '/images/cs-api-rm:1?platforms=x'

  # Info: the firewall backend from 1.49, the bridge netfilter fields
  # before 1.50.
  eq api-info-no-firewall-1.48 no got 1.48 /info has FirewallBackend
  eq api-info-firewall-1.49 yes got 1.49 /info has FirewallBackend Driver
  bridge_nf() { got 1.49 /info value BridgeNfIptables; got 1.49 /info value BridgeNfIp6tables; }
  eq api-info-bridge-nf-1.49 "false|false" bridge_nf
  eq api-info-no-bridge-nf-1.50 no got 1.50 /info has BridgeNfIptables
  # Disk usage: each kind's usage beside the old fields from 1.52, only
  # it with verbose; the kinds a request names.
  eq api-df-legacy-1.51 "LayersSize,Images,Containers,Volumes,BuildCache" got 1.51 /system/df keys
  eq api-df-usage-1.52 "LayersSize,Images,Containers,Volumes,BuildCache,ImageUsage,ContainerUsage,VolumeUsage,BuildCacheUsage" got 1.52 /system/df keys
  eq api-df-verbose-1.52 "ImageUsage,ContainerUsage,VolumeUsage,BuildCacheUsage" got 1.52 '/system/df?verbose=1' keys
  eq api-df-type-1.52 "LayersSize,Images,ImageUsage" got 1.52 '/system/df?type=image' keys
  eq api-df-type-unknown '400 {"message":"unknown object type: x"}' said_at 1.52 GET '/system/df?type=x'
  matches api-df-container-usage-1.52 '^[1-9][0-9]*$' got 1.52 /system/df value ContainerUsage TotalCount

  # Events: before 1.52 a container's carry the deprecated status, id and
  # from, as application/json; then application/jsonl in moby's field
  # order, and the JSON stream types a client accepts.
  ev_since=$(date +%s)
  $D create --name cs-api-ev "$I" true >/dev/null
  ev_until=$(($(date +%s) + 1))
  EV="/events?since=$ev_since&until=$ev_until&filters=$(urlq '{"container":["cs-api-ev"],"event":["create"]}')"
  first_event() {
    first_event_v=$1
    shift
    first_event_body=$(curl -fsS --unix-socket "$SOCK" "http://engine/v$first_event_v$EV") || return 1
    printf '%s\n' "$first_event_body" | head -n 1 | python3 "$H/json_get.py" "$@"
  }
  legacy_event() { first_event 1.51 value status; first_event 1.51 value from; }
  eq api-events-legacy-1.51 "\"create\"|\"$I\"" legacy_event
  eq api-events-no-legacy-1.52 no first_event 1.52 has status
  eq api-events-field-order-1.52 "Type,Action,Actor,scope,time,timeNano" first_event 1.52 keys
  eq api-events-type-1.51 "200|Content-Type: application/json" heard 1.51 "$EV" Content-Type
  eq api-events-type-1.52 "200|Content-Type: application/jsonl" heard 1.52 "$EV" Content-Type
  first_byte() {
    first_byte_body=$(curl -fsS --unix-socket "$SOCK" -H "Accept: $1" "http://engine/v1.52$EV") || return 1
    printf '%s' "$first_byte_body" | head -c 1 | od -An -tx1 | tr -d ' '
  }
  eq api-events-json-seq 1e first_byte application/json-seq
  # Build-cache prune reads its space options from 1.48, as integers.
  eq api-build-prune-bytes-1.48 '400 {"message":"reserved-space is in bytes and expects an integer, got x: strconv.Atoi: parsing \"x\": invalid syntax"}' said_at 1.48 POST '/build/prune?reserved-space=x'
  eq api-build-prune-bytes-ignored-1.47 200 status_at 1.47 POST '/build/prune?reserved-space=x'
  # Logs as JSON from 1.54 (moby's experimental format=json).
  $D run --name cs-api-log "$I" echo hi >/dev/null
  LOG='/containers/cs-api-log/logs?stdout=1&format=json'
  log_line() { got 1.54 "$LOG" value Line; got 1.54 "$LOG" value Source; got 1.54 "$LOG" keys; }
  eq api-logs-json-1.54 '"hi\n"|"stdout"|Line,Source,Timestamp' log_line
  eq api-logs-json-type-1.54 "200|Content-Type: application/jsonl" heard 1.54 "$LOG" Content-Type
  eq api-logs-json-ignored-1.53 "200|Content-Type: application/vnd.docker.multiplexed-stream" heard 1.53 "$LOG" Content-Type
  eq api-logs-format-unsupported-1.54 '400 {"message":"unsupported log format"}' said_at 1.54 GET '/containers/cs-api-log/logs?stdout=1&format=text'
  cleanup
  $D network rm cs-api-net >/dev/null 2>&1
  $D volume rm -f cs-api-vd cs-api-bv >/dev/null 2>&1
  $D rmi cs-api-rm:1 >/dev/null 2>&1
fi

if named_section socket-streams; then
  section "socket streams"
  eq socket-copy-out-keeps-exec-responsive "exec answered and copy completed" python3 "$here/lib/socket_archive.py" "$ENGINE"
  has socket-relay-keeps-exec-responsive "relay held; exec answered in" python3 "$here/lib/socket_relay.py" "$ENGINE"
  eq socket-run-stdin-eof "stdin ended 9 of 9" python3 "$here/lib/socket_stdin.py"
fi

if want mirrors && [ -z "${CTRS_TEST_MIRROR_SOCKET:-}" ]; then
  if named_section mirrors; then fail mirrors 'CTRS_TEST_MIRROR_SOCKET set' 'unset'; else skip mirrors 'no test mirror engine'; fi
fi

if want mirrors && [ -n "${CTRS_TEST_MIRROR_SOCKET:-}" ]; then
  section "mirrors"
  mirror_docker() { $D -H "unix://$CTRS_TEST_MIRROR_SOCKET" "$@"; }
  mirror_logs() { mirror_docker logs ctrs-test-mirror 2>&1; }
  mirror_get_ok() {
    awk -v first="$mirror_first_line" -v path="$1" 'NR >= first && index($0, "GET " path) && index($0, "\" 200 ") {found=1} END {if (found) print "200"; else exit 1}' "$TMPDIR/cs-mirror-after"
  }
  # A Docker Hub image no other section pulls: pulling one through the mirror
  # is only proof that the mirror served its blobs when the engine under test
  # does not already have them, and the transfer section pulls
  # httpd:2.4-alpine from another registry, which leaves the same blobs in
  # the store (CTRS-208).
  mirror_image=${CTRS_TEST_MIRROR_IMAGE:-alpine:3.22}
  mirror_repo=${mirror_image%%:*}
  mirror_url="http://${CTRS_TEST_MIRROR:?set CTRS_TEST_MIRROR}/"
  eq mirror-info "$mirror_url" $D info --format '{{range .RegistryConfig.Mirrors}}{{.}}{{end}}'
  $D image rm "$mirror_image" >/dev/null 2>&1 || :
  mirror_logs >"$TMPDIR/cs-mirror-before" || fail mirror-log 'mirror log available' 'logs failed'
  mirror_first_line=$(wc -l <"$TMPDIR/cs-mirror-before")
  mirror_first_line=$((mirror_first_line + 1))
  if $D pull "$mirror_image" >/dev/null 2>&1; then
    mirror_logs >"$TMPDIR/cs-mirror-after" || fail mirror-log 'mirror log available' 'logs failed'
    eq mirror-manifest 200 mirror_get_ok "/v2/library/$mirror_repo/manifests/"
    eq mirror-blob 200 mirror_get_ok "/v2/library/$mirror_repo/blobs/"
  else
    fail mirror-pull 'docker.io pull succeeds' 'pull failed'
  fi
  mirror_logs >"$TMPDIR/cs-mirror-before"
  if pull_retry $D pull public.ecr.aws/docker/library/busybox:1.37.0 >/dev/null 2>&1; then
    mirror_logs >"$TMPDIR/cs-mirror-after"
    if cmp -s "$TMPDIR/cs-mirror-before" "$TMPDIR/cs-mirror-after"; then pass; else fail mirror-non-hub 'no mirror requests' 'mirror log changed'; fi
  else
    fail mirror-non-hub 'non-docker.io pull succeeds' 'pull failed'
  fi
  MIRROR_STOPPED=1
  if mirror_docker stop ctrs-test-mirror >/dev/null; then
    if $D pull hello-world:latest >/dev/null 2>&1; then pass; else fail mirror-fallback 'pull succeeds with mirror down' 'pull failed'; fi
    if mirror_docker start ctrs-test-mirror >/dev/null; then MIRROR_STOPPED=; else fail mirror-restart 'mirror starts' 'start failed'; fi
  else
    fail mirror-stop 'mirror stops' 'stop failed'
  fi
fi

if named_section engine; then
  section "engine restart"
  # moby's restore restarts, at daemon start, each container that has run
  # and whose restart manager says so: always, unless-stopped unless a user
  # stopped it, on-failure after a failed exit within its retries, a user's
  # stop or not. Its shutdown stops each container as `docker stop` does,
  # and every events stream ends cleanly after the last of them.
  if [ -z "${ENGINE_RESTART:-}" ]; then
    fail engine-restart "ENGINE_RESTART set" "unset"
  else
    for n in cs-er-fail cs-er-clean cs-er-stopped cs-er-never cs-er-spent cs-er-always cs-er-usr1; do named "$n"; done
    trap_exit() { printf 'trap "exit %s" TERM; while :; do sleep 1; done' "$1"; }
    $D run -d --name cs-er-fail --restart on-failure:3 "$I" sh -c "$(trap_exit 7)" >/dev/null
    $D run -d --name cs-er-clean --restart on-failure:3 "$I" sh -c "$(trap_exit 0)" >/dev/null
    $D run -d --name cs-er-stopped --restart on-failure:3 "$I" sh -c "$(trap_exit 7)" >/dev/null
    $D stop cs-er-stopped >/dev/null
    $D create --name cs-er-never --restart always "$I" sleep 300 >/dev/null
    $D run -d --name cs-er-spent --restart on-failure:1 "$I" sh -c 'exit 3' >/dev/null
    $D run -d --name cs-er-always --restart always "$I" sleep 300 >/dev/null
    $D stop cs-er-always >/dev/null
    $D run -d --name cs-er-usr1 --stop-signal SIGUSR1 --stop-timeout 2 "$I" sleep 300 >/dev/null
    for _ in $(seq 50); do
      [ "$($D inspect -f '{{.RestartCount}} {{.State.Status}}' cs-er-spent)" = "1 exited" ] && break
      sleep 0.2
    done
    $D events --filter container=cs-er-fail --filter container=cs-er-usr1 --format '{{.Actor.Attributes.name}} {{.Action}} {{index .Actor.Attributes "signal"}}{{index .Actor.Attributes "exitCode"}}' >"$TMPDIR/cs-er-events" 2>&1 &
    events_pid=$!
    sleep 1
    restarted=$(sh -c "$ENGINE_RESTART" 8>&- 2>&1) || fail engine-restart "the engine restarted" "$restarted"
    wait "$events_pid"
    events_status=$?
    for _ in $(seq 100); do
      [ "$($D inspect -f '{{.State.Status}}' cs-er-fail 2>/dev/null)" = running ] && [ "$($D inspect -f '{{.State.Status}}' cs-er-stopped 2>/dev/null)" = running ] && break
      sleep 0.3
    done
    states() { for n in "$@"; do $D inspect -f "$n {{.State.Status}} {{.State.ExitCode}} {{.RestartCount}}" "$n"; done; }
    eq engine-restart-policies "cs-er-fail running 0 0|cs-er-clean exited 0 0|cs-er-stopped running 0 0|cs-er-never created 0 0|cs-er-spent exited 3 1|cs-er-always running 0 0" states cs-er-fail cs-er-clean cs-er-stopped cs-er-never cs-er-spent cs-er-always
    eq engine-stop-events-end-cleanly 0 echo "$events_status"
    # Its kills in order, then stop and die, which Docker logs from two
    # goroutines in either order.
    stopped_events() { grep "^$1 kill" "$TMPDIR/cs-er-events"; grep -e "^$1 stop" -e "^$1 die" "$TMPDIR/cs-er-events" | sort; }
    eq engine-stop-events-trapped "cs-er-fail kill 15|cs-er-fail die 7|cs-er-fail stop " stopped_events cs-er-fail
    eq engine-stop-events-killed "cs-er-usr1 kill 10|cs-er-usr1 kill 9|cs-er-usr1 die 137|cs-er-usr1 stop " stopped_events cs-er-usr1
    rm -f "$TMPDIR/cs-er-events"
    cleanup
  fi
fi

printf '\n%d passed, %d failed, %d skipped\n' "$PASS" "$FAIL" "$SKIP"
printf '%s' "$FAILED"
[ "$FAIL" -eq 0 ]
