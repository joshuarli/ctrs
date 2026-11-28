#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w11-private-growth"
release="$root/.work/wt/mac-layer-release"
logs="$root/.work/tmp/w11-growth-proof"
worker_receipt="$root/.work/native-perf/results/w11-mixed-20261122T091336-64f6/orbstack/resource-plan.json"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for W12 before the W11 growth diagnostic with APFS private bytes.\n'
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 81487 "Sun Nov 22 10:05:52 2026"
test "$(git -C "$lane" rev-parse HEAD)" = dc198a9ec1448f8d72b22312260d073df11b55f9
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$root/.work/tmp/mac-layer-release/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
jaq -e '.owned_files | length == 2 and all(type == "string")' "$worker_receipt"
backings=("${(@f)$(jaq -r '.owned_files[]' "$worker_receipt")}")
private=$(mktemp -d "$root/.work/tmp/w11g.XXXXXX")
perf-gate-ready -1
export CTRS_CPUS=9 CTRS_MEMORY_MIB=8192 CTRS_GUEST_DIR="$release/guest/out"
export PYTHONPATH="$lane/bench/native:$lane/bench/native/diagnostics"
failed=0
for engine in ctrs orbstack; do
    printf 'W11 short growth diagnostic on %s\n' "$engine"
    log="$logs/$engine.log"
    if python3 - "$root" "$release" "$private" "$engine" "${backings[@]}" >"$log" 2>&1 <<'PY'
from pathlib import Path
import sys
import time
import mixed_pilot
import runner

root, release, private = map(Path, sys.argv[1:4])
engine, *backings = sys.argv[4:]
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
deadline = time.time() + 420
sys.argv = [mixed_pilot.__file__, '--portfolio-layout', str(runner.WORK / 'inputs/w8-portfolio-v6/layout'),
            '--worker-layout', str(runner.WORK / 'inputs/w11-worker-v5/layout'),
            '--ctrs-binary', str(release / 'target/release/ctrs'), '--engines', engine,
            '--work-deadline-epoch', str(deadline), '--drain-deadline-epoch', str(deadline + 180),
            '--cleanup-deadline-epoch', str(deadline + 360), '--resource-observation-seconds', '32']
if engine == 'ctrs':
    sys.argv.extend(('--ctrs-root', str(private / 'ctrs')))
else:
    for backing in backings:
        sys.argv.extend(('--orbstack-storage-file', backing))
raise SystemExit(mixed_pilot.main())
PY
    then
        cat "$log"
    else
        result=$?
        printf 'W11 %s exited %d\n' "$engine" "$result"
        cat "$log"
        failed=1
    fi
done
exit "$failed"
