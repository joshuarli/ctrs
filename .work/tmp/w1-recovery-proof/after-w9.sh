#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w1-recovery"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for W2, profiler builds, and the W3 and W9 admission pairs.\n'
wait_for_process 66449 "Sun Nov 22 09:16:35 2026"
wait_for_process 66886 "Sun Nov 22 09:19:32 2026"
wait_for_process 67344 "Sun Nov 22 09:22:25 2026"
wait_for_process 68140 "Sun Nov 22 09:26:10 2026"
test -f "$root/.work/native-perf/pyramid/20261122T171635Z/summary.json"
test "$(git -C "$lane" rev-parse HEAD)" = be29aa5a23f84c0c7bcbf0e39e80bf06c12c1ea6
test -z "$(git -C "$lane" status --porcelain)"
perf-gate-ready -1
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
sys.argv = [str(Path(runner.__file__)), 'baseline', '--case', 'W1',
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--pairs', '10', '--pair-quiet-load', '4', '--max-pairs', '16']
raise SystemExit(runner.main())
PY
