#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w8-storage-proof"
worker_receipt="$root/.work/native-perf/results/w11-mixed-20261122T091336-64f6/orbstack/resource-plan.json"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the W2 observer confirmation and W9 cohort.\n'
wait_for_process 73517 "Sun Nov 22 09:44:46 2026"
wait_for_process 74313 "Sun Nov 22 09:47:52 2026"
test "$(git -C "$lane" rev-parse HEAD)" = 50c827da241f9fd172ae7d80fd83c63ca18a77f2
test -z "$(git -C "$lane" status --porcelain)"
jaq -e '.owned_files | length == 2 and all(type == "string")' "$worker_receipt"
backings=("${(@f)$(jaq -r '.owned_files[]' "$worker_receipt")}")
perf-gate-ready -1
export CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native"
failed=0
for load in no-load under-load; do
    for content in retained derived; do
        printf 'W8 allocation diagnostic %s %s\n' "$content" "$load"
        log="$root/.work/tmp/w8-storage-proof/$content-$load.log"
        if python3 - "$root" "$content" "$load" "${backings[@]}" >"$log" 2>&1 <<'PY'
from pathlib import Path
import sys
import runner

root = Path(sys.argv[1])
content, load, *backings = sys.argv[2:]
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
sys.argv = [str(Path(runner.__file__)), 'w8-baseline', '--layout',
            str(runner.WORK / 'inputs/w8-portfolio-v6/layout'),
            '--ctrs-binary', str(root / 'target/release/ctrs'),
            '--resource-lane', 'installed-default', '--diagnostic', '--pairs', '1',
            '--content', content]
for backing in backings:
    sys.argv.extend(('--orbstack-storage-file', backing))
if load == 'under-load':
    sys.argv.append('--under-load')
raise SystemExit(runner.main())
PY
        then
            cat "$log"
        else
            result=$?
            printf 'W8 diagnostic exited %d\n' "$result"
            cat "$log"
            failed=1
        fi
    done
done
exit "$failed"
