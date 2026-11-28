#!/bin/zsh
set -euo pipefail
w1=21399
w1_started="Sun Nov 22 11:14:17 2026"
old=15890
old_started="Sun Nov 22 11:05:02 2026"
first=16158
test "$(ps -p "$w1" -o lstart= | xargs)" = "$w1_started"
test "$(ps -p "$w1" -o command= | xargs)" = "zsh .work/tmp/w1-cold-start/after-mac-tail.sh"
test "$(ps -p "$old" -o lstart= | xargs)" = "$old_started"
test "$(ps -p "$old" -o command= | xargs)" = "zsh .work/tmp/mac-native-tail/requeue.sh"
test "$(ps -p "$old" -o pgid= | xargs)" = "$old"
test "$(ps -p "$first" -o ppid=,pgid= | xargs)" = "$old $old"
test "$(ps -p "$first" -o command= | xargs)" = "zsh .work/tmp/mac-runtime-checks/after-w12-watch.sh"
test "$(ps -p 94343 -o lstart= | xargs)" = "Sun Nov 22 10:29:38 2026"
test "$(tail -1 .work/tmp/mac-runtime-checks/run.log)" = "Waiting for the signed release and W12 watcher cohorts."
test "$(tail -1 .work/tmp/w1-cold-start/run.log)" = "Waiting for the serial Mac campaign queue before the cold W1 admission."
typeset -a stages
stages=(
  mac-runtime-checks/after-w12-watch.sh
  mac-httpie-freeze/after-runtime.sh
  mac-httpie-cohort/after-freeze.sh
  w11-lifecycle/after-httpie.sh
  w4-pipeline-cohort/after-w11.sh
  w13-host-headroom/after-w4.sh
  w10-cache-attribution/after-w13.sh
  w12-other-layouts/after-w10-trace.sh
)
for stage in "${stages[@]}"; do
    zsh -n ".work/tmp/$stage"
done
kill -STOP "$w1"
[[ "$(ps -p "$w1" -o state= | xargs)" == T* ]]
/bin/kill -TERM -- "-$old"
for attempt in {1..10}; do
    if ! ps -axo pgid=,state= | awk -v group="$old" '$1 == group && $2 !~ /^Z/ {live=1} END {exit !live}'; then
        break
    fi
    sleep 1
done
if ps -axo pgid=,state= | awk -v group="$old" '$1 == group && $2 !~ /^Z/ {live=1} END {exit !live}'; then
    printf 'The previous serial tail is still active.\n' >&2
    exit 1
fi
printf 'The serial tail is waiting on W12-watch. W1 resumes after all eight stages finish.\n'
failed=0
for stage in "${stages[@]}"; do
    log=".work/tmp/${stage:h}/run.log"
    printf '%s start %s\n' "$(date -u +%FT%TZ)" "$stage"
    result=0
    if [[ "$stage" == mac-runtime-checks/after-w12-watch.sh ]]; then
        printf 'Retry with the host Rust wrapper disabled for these release tests.\n' >>"$log"
        RUSTC_WRAPPER="" zsh ".work/tmp/$stage" >>"$log" 2>&1 || result=$?
    else
        zsh ".work/tmp/$stage" >>"$log" 2>&1 || result=$?
    fi
    printf '%s exit %s %s\n' "$(date -u +%FT%TZ)" "$result" "$stage"
    if (( result != 0 )); then
        failed=1
    fi
done
test "$(ps -p "$w1" -o lstart= | xargs)" = "$w1_started"
[[ "$(ps -p "$w1" -o state= | xargs)" == T* ]]
kill -CONT "$w1"
exit "$failed"
