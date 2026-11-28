#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w14-buffered-frames"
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
printf 'Waiting for the signed Mac release and native comparison queue.\n'
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 84287 "Sun Nov 22 10:11:26 2026"
wait_for_process 86892 "Sun Nov 22 10:15:47 2026"
test "$(git -C "$lane" rev-parse HEAD)" = ce5055587f9b7f609925f65eb8eb6b42e26a26b8
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$release_logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
scratch=$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$release_logs/run.log")
test -d "$scratch/engines/ctrs-warm"
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
python3 - "$root" "$release" "$scratch" <<'PY'
from pathlib import Path
import sys
import runner

root, release, scratch = map(Path, sys.argv[1:4])
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
sys.argv = [runner.__file__, 'baseline', '--case', 'W14', '--lifecycle-mode', 'idle-resume',
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--pairs', '10', '--pair-quiet-load', '4', '--max-pairs', '16']
raise SystemExit(runner.main())
PY
