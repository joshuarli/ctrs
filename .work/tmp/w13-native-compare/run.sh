#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-w13-capacity"
logs="$root/.work/tmp/w13-native-compare"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1
previous='Sun Nov 22 18:58:06 2026'
[[ "$(ps -p 36648 -o command= | xargs)" == 'zsh .work/tmp/mac-w10-refusal50/run.sh' ]]
[[ "$(ps -p 36648 -o lstart= | xargs)" == "$previous" ]]
printf 'Waiting for the existing native queue before comparing W13 receivers.\n'
while [[ "$(ps -p 36648 -o lstart= | xargs)" == "$previous" &&
         "$(ps -p 36648 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 8c1c25d ]]
test -z "$(git -C "$lane" status --porcelain)"
perf-gate-ready -1 || true
export PYTHONPATH="$lane/bench/native"
python3 "$logs/compare.py" "$logs" >"$logs/comparison.jsonl"
perf-gate-ready -1 || true
