#!/bin/sh
# SCHED_FIFO progress (CTRS-20): builds tests/sched-fifo-progress.c and runs
# its pair, pair-sleep and saturate scenarios, printing the kernel's RT
# throttling settings first. Runs inside an Alpine container with CAP_SYS_NICE. Any
# engine can run it:
#
#   docker run --rm --cap-add SYS_NICE -v "$PWD/tests:/t:ro" alpine:3.22 sh /t/sched-fifo-progress.sh [TRIALS]
#
# Exit status: 0 every trial progressed, 1 a stall or error, 77 SCHED_FIFO denied.
trials=${1:-6}
timeout 120 apk add -q gcc musl-dev >/dev/null 2>&1 || { echo "setup FAIL: apk add"; exit 1; }
work=$(mktemp -d "${TMPDIR:-/tmp}/fifo.XXXXXX") || exit 1
gcc -O1 -pthread -o "$work/fifo" /t/sched-fifo-progress.c || { echo "setup FAIL: build"; exit 1; }
echo "kernel $(uname -r), $(getconf _NPROCESSORS_ONLN) CPUs online"
for knob in sched_rt_runtime_us sched_rt_period_us sched_rr_timeslice_ms; do
  echo "$knob $(cat "/proc/sys/kernel/$knob" 2>&1)"
done
status=0
"$work/fifo" pair "$trials" 1500 300 || status=$?
[ "$status" = 77 ] && exit 77
"$work/fifo" pair-sleep "$trials" 1500 300 || status=1
"$work/fifo" saturate "$trials" 3000 2500 || { rc=$?; [ "$rc" = 77 ] && exit 77; status=1; }
exit "$status"
