#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w12-watch-cohorts"
logs="$root/.work/tmp/w12-watch-cohorts"
release="$root/.work/wt/mac-layer-release"
release_logs="$root/.work/tmp/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the signed Mac release and the W3 migration comparison.\n'
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 90916 "Sun Nov 22 10:22:31 2026"
wait_for_process 93126 "Sun Nov 22 10:27:04 2026"
test "$(git -C "$lane" rev-parse HEAD)" = b7c59e1c5501bc2c92c26326dd295c05730d477b
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$release_logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
scratch=$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$release_logs/run.log")
test -d "$scratch/engines/ctrs-warm"
spec="$lane/bench/native/fixtures/w12/workload.json"
printf '%s  %s\n' "$(jaq -r .source.sha256 "$spec")" "$root/.work/tmp/kutt.tar.gz" \
    "$(jaq -r .prepared_image.archive_sha256 "$spec")" "$root/.work/tmp/w12-image.tar" | shasum -a 256 --check
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
run_condition() {
    local mount=$1 pairs=$2 limit=$3
    python3 - "$root" "$release" "$scratch" "$mount" "$pairs" "$limit" <<'PY'
from pathlib import Path
import sys
import runner
import workspace

root, release, scratch = map(Path, sys.argv[1:4])
mount, pairs, limit = sys.argv[4:]
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
workspace.INPUTS = root / '.work/tmp'
sys.argv = [runner.__file__, 'baseline', '--case', 'W12-watch', '--watch-mount', mount,
            '--watch-edits', '60', '--a', 'ctrs', '--b', 'orbstack', '--resource-lane',
            'installed-default', '--pairs', pairs, '--pair-quiet-load', '4', '--max-pairs', limit]
raise SystemExit(runner.main())
PY
}
failed=0
for mount in bind volume; do
    perf-gate-ready -1
    printf 'W12-watch %s native admission\n' "$mount"
    if run_condition "$mount" 1 2 2>&1 | tee "$logs/$mount-admission.log"; then
        printf 'W12-watch %s full cohort\n' "$mount"
        if ! run_condition "$mount" 10 16 2>&1 | tee "$logs/$mount-cohort.log"; then
            failed=1
        fi
    else
        failed=1
    fi
done
exit "$failed"
