#!/bin/zsh
set -euo pipefail
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$PWD/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
expected_start="Sun Nov 22 09:08:25 2026"
printf 'Waiting for the W8 and W11 observation queue (PID 64680).\n'
while [[ "$(ps -p 64680 -o lstart= | xargs)" == "$expected_start" ]]; do
    sleep 10
done
test "$(git branch --show-current)" = main
test -z "$(git status --porcelain)"
printf 'W2 collection source: %s\n' "$(git rev-parse HEAD)"
python3 bench/native/pyramid.py run \
    --name w2-container-to-container-fixed-work-c8:cohort \
    --name w2-published-port-fixed-offered-rate:cohort \
    --name w2-container-to-container-fixed-offered-rate:cohort
