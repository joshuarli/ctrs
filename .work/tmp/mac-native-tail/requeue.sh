#!/bin/zsh
set -euo pipefail
typeset -a stages pids starts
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
pids=(95824 97782 1338 4805 7068 8486 12830 13824)
starts=(
  "Sun Nov 22 10:32:29 2026" "Sun Nov 22 10:36:14 2026"
  "Sun Nov 22 10:41:36 2026" "Sun Nov 22 10:46:49 2026"
  "Sun Nov 22 10:50:42 2026" "Sun Nov 22 10:53:08 2026"
  "Sun Nov 22 11:00:14 2026" "Sun Nov 22 11:01:46 2026"
)
for i in {1..8}; do
    pid=$pids[$i]
    stage=$stages[$i]
    [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$starts[$i]" ]]
    [[ "$(ps -p "$pid" -o command=)" == "zsh .work/tmp/$stage" ]]
    [[ "$(wc -l < ".work/tmp/${stage:h}/run.log" | xargs)" == 1 ]]
    [[ "$(tail -1 ".work/tmp/${stage:h}/run.log")" == "Waiting for "* ]]
done
for i in {8..1}; do
    pid=$pids[$i]
    [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$starts[$i]" ]]
    kill -TERM "$pid"
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$starts[$i]" ]]; do
        sleep 0.2
    done
done
PATH="/opt/homebrew/bin:$PATH" PYTHONDONTWRITEBYTECODE=1 python3 - <<'PY'
from pathlib import Path
runtime = Path('.work/tmp/mac-runtime-checks/after-w12-watch.sh')
source = runtime.read_text()
old = 'codesign -d --entitlements - "$binary"'
assert source.count(old) == 1
runtime.write_text(source.replace(old, 'codesign --display --xml --entitlements - "$binary"'))
w12 = Path('.work/tmp/w12-other-layouts/after-w10-trace.sh')
source = w12.read_text()
assert source.count('status=$?') == 1 and source.count('"$status"') == 1
w12.write_text(source.replace('status=$?', 'result=$?').replace('"$status"', '"$result"'))
PY
for stage in "$stages[@]"; do
    zsh -n ".work/tmp/$stage"
done
printf 'Resumed eight waiting stages in the original order. First stage still waits for W12-watch.\n'
failed=0
for stage in "$stages[@]"; do
    log=".work/tmp/${stage:h}/run.log"
    printf '%s start %s\n' "$(date -u +%FT%TZ)" "$stage"
    printf 'Resumed by the serial Mac continuation with verified dependency order.\n' >>"$log"
    if zsh ".work/tmp/$stage" >>"$log" 2>&1; then
        printf '%s pass %s\n' "$(date -u +%FT%TZ)" "$stage"
    else
        result=$?
        printf '%s exit %s %s\n' "$(date -u +%FT%TZ)" "$result" "$stage"
        failed=1
    fi
done
exit "$failed"
