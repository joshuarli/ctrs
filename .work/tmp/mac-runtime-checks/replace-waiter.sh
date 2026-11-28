#!/bin/zsh
set -euo pipefail
root=$PWD
logs="$root/.work/tmp/mac-runtime-checks"
parent=37514
child=37716
parent_start='Sun Nov 22 11:39:43 2026'
child_start='Sun Nov 22 11:39:43 2026'
parent_verified() {
    [[ "$(ps -p "$parent" -o lstart= | xargs)" == "$parent_start" &&
       "$(ps -p "$parent" -o command= | xargs)" == 'zsh .work/tmp/mac-native-tail/without-runtime-wrapper.sh' ]]
}
parent_verified
[[ "$(ps -p "$child" -o lstart= | xargs)" == "$child_start" ]]
[[ "$(ps -p "$child" -o command= | xargs)" == 'zsh .work/tmp/mac-runtime-checks/after-w12-watch.sh' ]]
[[ "$(ps -p "$child" -o ppid= | xargs)" == "$parent" ]]
[[ "$(ps -p 94343 -o lstart= | xargs)" == 'Sun Nov 22 10:29:38 2026' ]]
[[ "$(tail -1 "$logs/run.log")" == 'Waiting for the signed release and W12 watcher cohorts.' ]]
resume_parent() {
    if parent_verified && [[ "$(ps -p "$parent" -o state= | xargs)" == T* ]]; then
        kill -CONT "$parent"
    fi
}
trap resume_parent EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
kill -STOP "$parent"
[[ "$(ps -p "$parent" -o state= | xargs)" == T* ]]
[[ "$(ps -p "$child" -o lstart= | xargs)" == "$child_start" ]]
kill -TERM "$child"
for attempt in {1..15}; do
    child_state=$(ps -p "$child" -o state= | xargs)
    [[ -z "$child_state" || "$child_state" == Z* ]] && break
    sleep 1
done
[[ -z "$child_state" || "$child_state" == Z* ]]
printf 'Replaced the pre-start runtime waiter to separate Cargo JSON from progress output. The serial controller may report the retired waiter exit.\n' >>"$logs/run.log"
rc=0
RUSTC_WRAPPER="" zsh "$logs/after-w12-watch-clean-json.sh" >>"$logs/run.log" 2>&1 || rc=$?
printf 'Corrected runtime stage exit %s at %s\n' "$rc" "$(date -u +%FT%TZ)" >>"$logs/run.log"
exit "$rc"
