#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w6-memory-candidate"
receipt="$root/.work/native-perf/pyramid/20261122T153402Z/summary.json"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1
expected_start="Sun Nov 22 07:34:01 2026"
printf 'Waiting for W13 overlap cohort (PID 53519, %s)\n' "$expected_start"
while [[ "$(ps -p 53519 -o lstart= | xargs)" == "$expected_start" ]]; do
    sleep 10
done
if [[ ! -f "$receipt" ]]; then
    printf 'W13 process ended without a terminal summary.\n' >&2
    exit 1
fi
jaq -e '.workloads[] | select(.name == "w13-overlap:cohort") | .status == "ok" and .exit == 0' "$receipt"
perf-gate-ready -1
test "$(git -C "$lane" rev-parse HEAD)" = fae1787$(git -C "$lane" rev-parse HEAD | cut -c8-)
test -z "$(git -C "$lane" status --porcelain)"
python3 bench/native/pyramid.py check --name w6-build
export CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native"
python3 - "$root" <<'PY'
from pathlib import Path
import sys
import runner

root = Path(sys.argv[1])
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = root / 'target/release/ctrs'
sys.argv = [str(Path(runner.__file__)), 'baseline', '--case', 'W6',
            '--a', 'ctrs', '--b', 'ctrs', '--resource-lane', 'installed-default',
            '--candidate-memory-mib', '6144', '--pairs', '1', '--pair-quiet-load', '4']
raise SystemExit(runner.main())
PY
