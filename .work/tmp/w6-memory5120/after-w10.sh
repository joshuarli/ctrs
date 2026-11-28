#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w6-memory5120"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the existing native queue before screening the 5 GiB W6 candidate.\n'
wait_for_process 73517 "Sun Nov 22 09:44:46 2026"
wait_for_process 74313 "Sun Nov 22 09:47:52 2026"
wait_for_process 74682 "Sun Nov 22 09:49:13 2026"
wait_for_process 74866 "Sun Nov 22 09:49:41 2026"
wait_for_process 76087 "Sun Nov 22 09:53:21 2026"
wait_for_process 77478 "Sun Nov 22 09:56:56 2026"
test "$(git -C "$lane" rev-parse HEAD)" = 34141a311a97200f28908d0d6aab8bf411203d3a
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
            '--a', 'ctrs', '--b', 'ctrs', '--resource-lane', 'installed-default',
            '--candidate-memory-mib', '5120', '--pairs', '10', '--pair-quiet-load', '4',
            '--max-pairs', '16']
raise SystemExit(runner.main())
PY
