#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w11-lifecycle"
release="$root/.work/wt/mac-layer-release"
logs="$root/.work/tmp/w11-lifecycle"
worker_receipt="$root/.work/native-perf/results/w11-mixed-20261122T091336-64f6/orbstack/resource-plan.json"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the signed Mac release and HTTPie first-use cohort.\n'
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 1338 "Sun Nov 22 10:41:36 2026"
test "$(git -C "$lane" rev-parse HEAD)" = ae96711a45e7a3ee24c178d3340af07a632d893f
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$root/.work/tmp/mac-layer-release/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
jaq -e '.owned_files | length == 2 and all(type == "string")' "$worker_receipt"
backings=("${(@f)$(jaq -r '.owned_files[]' "$worker_receipt")}")
private=$(mktemp -d "$root/.work/tmp/w11l.XXXXXX")
perf-gate-ready -1
export CTRS_CPUS=9 CTRS_MEMORY_MIB=8192 CTRS_GUEST_DIR="$release/guest/out"
export PYTHONPATH="$lane/bench/native:$lane/bench/native/diagnostics"
failed=0
for engine in ctrs orbstack; do
    printf 'W11 persistent service lifecycle diagnostic on %s\n' "$engine"
    log="$logs/$engine.log"
    if python3 - "$root" "$release" "$private" "$engine" "${backings[@]}" >"$log" 2>&1 <<'PY'
from pathlib import Path
import sys
import mixed_pilot
import runner

root, release, private = map(Path, sys.argv[1:4])
engine, *backings = sys.argv[4:]
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
sys.argv = [mixed_pilot.__file__, '--portfolio-layout', str(runner.WORK / 'inputs/w8-portfolio-v6/layout'),
            '--worker-layout', str(runner.WORK / 'inputs/w11-worker-v5/layout'),
            '--ctrs-binary', str(release / 'target/release/ctrs'), '--engines', engine,
            '--cycles', '1', '--resource-observation-seconds', '32']
if engine == 'ctrs':
    sys.argv.extend(('--ctrs-root', str(private / 'ctrs')))
else:
    for backing in backings:
        sys.argv.extend(('--orbstack-storage-file', backing))
raise SystemExit(mixed_pilot.main())
PY
    then
        cat "$log"
        result=$(awk '/^RESULTS / {sub(/^RESULTS /, ""); print}' "$log")
        if ! jaq -e '.correctness.ok and .correctness.checks.same_service_processes and
              (.cycles | length == 1) and (.initial_service_lifecycle == .cycles[0].service_lifecycle)' \
              "$result/$engine/result.json"; then
            failed=1
        fi
    else
        result=$?
        printf 'W11 %s exited %d\n' "$engine" "$result"
        cat "$log"
        failed=1
    fi
done
exit "$failed"
