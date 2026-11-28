#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w10-recovery-inputs"
logs="$root/.work/tmp/w10-recovery-cohorts"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the existing W2, W9, W8 and W6 runs.\n'
wait_for_process 73517 "Sun Nov 22 09:44:46 2026"
wait_for_process 74313 "Sun Nov 22 09:47:52 2026"
wait_for_process 74682 "Sun Nov 22 09:49:13 2026"
wait_for_process 74866 "Sun Nov 22 09:49:41 2026"
wait_for_process 76087 "Sun Nov 22 09:53:21 2026"
test "$(git -C "$lane" rev-parse HEAD)" = ca24addf46833599bf8bd9d9c5d50a4407f84150
test -z "$(git -C "$lane" status --porcelain)"
perf-gate-ready -1
export CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native"
failed=0
for target in api db queue; do
    printf 'W10 %s recovery cohort\n' "$target"
    if python3 - "$root" "$target" "$logs/w4-worker.tar" >"$logs/$target.log" 2>&1 <<'PY'
from pathlib import Path
import sys
import runner

root, target, archive = Path(sys.argv[1]), sys.argv[2], Path(sys.argv[3])
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = root / 'target/release/ctrs'
runner.DOCKER = runner.find_docker()
if target == 'queue':
    orb = runner.Engine('orbstack', 'w10-common-worker', resource_lane='installed-default')
    ctrs = runner.Engine('ctrs', 'w10-common-worker', resource_lane='installed-default')
    try:
        orb.ensure_up()
        runner.prepare_w4_w5(orb, {'W4'}, archive)
        orb.sh(['image', 'save', '-o', str(archive), runner.W4_LATENCY_IMAGE], timeout=180)
        print('Common W4 worker archive SHA-256', runner.sha256_file(archive))
        ctrs.ensure_up()
        ctrs.sh(['image', 'load', '-i', str(archive)], timeout=180)
    finally:
        ctrs.stop()

sys.argv = [str(Path(runner.__file__)), 'baseline', '--case', 'W10',
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--interrupt-service', target, '--pairs', '10', '--pair-quiet-load', '4',
            '--max-pairs', '16']
if target == 'queue':
    sys.argv.extend(('--concurrency', '4'))
raise SystemExit(runner.main())
PY
    then
        cat "$logs/$target.log"
    else
        result=$?
        printf 'W10 %s exited %d\n' "$target" "$result"
        cat "$logs/$target.log"
        failed=1
    fi
done
exit "$failed"
