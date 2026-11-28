#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-w13-capacity"
logs="$root/.work/tmp/w13-sendfile-control"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1
previous='Sun Nov 22 20:44:38 2026'
[[ "$(ps -p 96867 -o command= | xargs)" == 'zsh .work/tmp/w2-private-trace-retry/queue.sh' ]]
[[ "$(ps -p 96867 -o lstart= | xargs)" == "$previous" ]]
printf 'Waiting for the existing native queue before the W13 sendfile control.\n'
while [[ "$(ps -p 96867 -o lstart= | xargs)" == "$previous" &&
         "$(ps -p 96867 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 8c1c25d ]]
test -z "$(git -C "$lane" status --porcelain)"
perf-gate-ready -1
export PYTHONPATH="$lane/bench/native"
python3 "$logs/compare.py" "$logs" >"$logs/comparison.jsonl"
perf-gate-ready -1 || true
