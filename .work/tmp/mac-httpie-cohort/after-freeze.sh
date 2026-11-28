#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-httpie-cohort"
logs="$root/.work/tmp/mac-httpie-cohort"
release="$root/.work/wt/mac-layer-release"
inputs="$root/.work/tmp/mac-httpie-freeze"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY CTRS_IDLE_SECS CTRS_CPUS CTRS_MEMORY_MIB BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the frozen native ARM64 HTTPie archive.\n'
wait_for_process 95824 "Sun Nov 22 10:32:29 2026"
wait_for_process 97782 "Sun Nov 22 10:36:14 2026"
test "$(git -C "$lane" rev-parse HEAD)" = baa21e20b10f48076a9d8dbaba028c071cdf5d3b
test -z "$(git -C "$lane" status --porcelain)"
test -s "$inputs/freeze.json"
test -s "$inputs/httpie-arm64.tar"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$root/.work/tmp/mac-layer-release/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
run_condition() {
    local pairs=$1
    python3 - "$root" "$release" "$inputs" "$pairs" <<'PY'
from pathlib import Path
import sys
import runner

root, release, inputs = map(Path, sys.argv[1:4])
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
sys.argv = [runner.__file__, 'httpie-first-use', '--archive', str(inputs / 'httpie-arm64.tar'),
            '--receipt', str(inputs / 'freeze.json'), '--ctrs-binary', str(release / 'target/release/ctrs'),
            '--pairs', sys.argv[4]]
raise SystemExit(runner.main())
PY
}
printf 'Running one imported-image admission pair.\n'
run_condition 1 2>&1 | tee "$logs/admission.log"
printf 'Running the ten-pair imported-image comparison.\n'
run_condition 10 2>&1 | tee "$logs/cohort.log"
