#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w8-storage-proof"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the W2, W9 and W8 runs before the W6 warm-build cohort.\n'
wait_for_process 73517 "Sun Nov 22 09:44:46 2026"
wait_for_process 74313 "Sun Nov 22 09:47:52 2026"
wait_for_process 74682 "Sun Nov 22 09:49:13 2026"
test "$(git -C "$lane" rev-parse HEAD)" = 50c827da241f9fd172ae7d80fd83c63ca18a77f2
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
sys.argv = [str(Path(runner.__file__)), 'baseline', '--case', 'W6',
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--build-cache', 'warm', '--pairs', '10', '--pair-quiet-load', '4',
            '--max-pairs', '16']
raise SystemExit(runner.main())
PY
