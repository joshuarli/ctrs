#!/bin/sh
# Docker create and update fields, each checked by its effect inside the
# container rather than by the request succeeding. Every expectation is what
# Docker Engine 29 does on the same kernel; run it against both engines:
#
#   CTRS_SOCKET=/path/to/ctrs.sock tests/compat-semantics.sh [SECTION...]
#   CTRS_SOCKET=/var/run/docker.sock tests/compat-semantics.sh   # the reference
#
# Sections: resources update namespaces security seccomp logging mounts fields
# images.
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
I=alpine:3.23
PY=python:3.13-alpine
SECCOMP_DEFAULT_URL=https://raw.githubusercontent.com/moby/profiles/seccomp/v0.3.0/seccomp/default.json
ENGINE=$($D version --format '{{.Server.Platform.Name}}') || exit 1
NCPU=$($D info --format '{{.NCPU}}') || exit 1
CLI=$($D version --format '{{.Client.Version}}') || exit 1
printf 'Engine: %s, %s CPUs, CLI %s\n' "$ENGINE" "$NCPU" "$CLI"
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
  for n in $NAMES; do $D rm -f "$n" >/dev/null 2>&1; done
  NAMES=
}
trap cleanup EXIT

for image in "$I" "$PY"; do
  $D image inspect "$image" >/dev/null 2>&1 || $D pull -q "$image" >/dev/null || exit 1
done

if want resources; then
  section "resources"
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
  # The guest kernel has no io.weight or io.max (no BFQ, iocost or
  # throttling): both engines fail the start on writing them.
  fails blkio-weight "io.weight" $D run --rm --blkio-weight 300 "$I" true
  fails blkio-weight-range "Range of blkio weight is from 10 to 1000" $D run --rm --blkio-weight 5 "$I" true
  fails device-read-bps "io.max" $D run --rm --device-read-bps /dev/vda:1mb "$I" true
  fails device-write-iops "io.max" $D run --rm --device-write-iops /dev/vda:100 "$I" true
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
  fails update-blkio-weight "io.weight" $D update --blkio-weight 300 cs-upd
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
  eq cgroupns-host "$host_cg" $D run --rm --cgroupns host "$I" readlink /proc/self/ns/cgroup
  matches cgroupns-host-path "^0::/.+" $D run --rm --cgroupns host "$I" cat /proc/self/cgroup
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
  eq masked-paths-default "/proc/bus ro|/proc/fs ro|/proc/interrupts rw|/proc/irq ro|/proc/keys rw|/proc/sys ro|/proc/timer_list rw|/sys/firmware ro|/sys/fs/cgroup ro" $D run --rm "$I" sh -c "awk '\$5 ~ \"^/(proc|sys)/\" {split(\$6, o, \",\"); print \$5, o[1]}' /proc/self/mountinfo | sort"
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
  i=$(id12 cs-fluent)
  fluent=$(got fluent-line | sed 's/\\x[0-9a-f][0-9a-f]/./g')
  for field in "b'..$i" ".source.stdout" ".log.fluent-line" ".container_name./cs-fluent" ".container_id"; do
    has "fluentd-forward $field" "$field" printf '%s' "$fluent"
  done
  fails fluentd-unreachable "dial tcp 127.0.0.1:1: connect: connection refused" $D run --rm --log-driver fluentd --log-opt fluentd-address=127.0.0.1:1 "$I" true
  fails journald-unavailable "journald" $D run --rm --log-driver journald "$I" true
  fails log-driver-unknown 'error looking up logging plugin nosuch: plugin "nosuch" not found' $D run --rm --log-driver nosuch "$I" true
  fails json-file-unknown-opt "unknown log opt 'foo' for json-file log driver" $D run --rm --log-opt foo=bar "$I" true
  fails local-unknown-opt "unknown log opt 'foo' for log driver local" $D run --rm --log-driver local --log-opt foo=bar "$I" true
  fails log-mode-invalid "logger: logging mode not supported: xx" $D run --rm --log-opt mode=xx "$I" true
  eq log-mode-non-blocking "nb" $D run --rm --log-opt mode=non-blocking --log-opt max-buffer-size=1m "$I" echo nb
  named cs-details
  $D run --name cs-details --label a=1 --log-opt labels=a --log-opt tag=tg "$I" echo detail-line >/dev/null
  eq log-details "a=1,tag=tg detail-line" $D logs --details cs-details
  cleanup
fi

if want mounts; then
  section "mounts"
  matches host-root-shared "^[0-9]+ [0-9]+ [0-9:]+ / / [^ ]+ shared:[0-9]+" host_cat mountinfo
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
  cleanup
fi

if want fields; then
  section "other fields"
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
  cleanup
  $D volume rm -f cs-vf cs-vd >/dev/null 2>&1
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
fi

printf '\n%d passed, %d failed, %d skipped\n' "$PASS" "$FAIL" "$SKIP"
printf '%s' "$FAILED"
[ "$FAIL" -eq 0 ]
