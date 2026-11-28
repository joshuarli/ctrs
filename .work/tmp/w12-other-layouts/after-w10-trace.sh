#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w12-measurement"
release="$root/.work/wt/mac-layer-release"
release_logs="$root/.work/tmp/mac-layer-release"
logs="$root/.work/tmp/w12-other-layouts"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
printf 'Waiting for the signed Mac build and W10 attribution diagnostic.\n'
while [[ "$(ps -p 12830 -o lstart= | xargs)" == "Sun Nov 22 11:00:14 2026" ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse HEAD)" = fa72716f7599aff7c3ee7231c1188b1a17a5f200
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
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
failed=0
for layout in bind-source-volume-deps all-volume; do
    printf 'W12 layout %s\n' "$layout"
    if python3 - "$root" "$release" "$scratch" "$layout" >"$logs/$layout.log" 2>&1 <<'PY'
from pathlib import Path
import sys
import runner
import workspace

root, release, scratch = map(Path, sys.argv[1:4])
layout = sys.argv[4]
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
workspace.INPUTS = root / '.work/tmp'
sys.argv = [runner.__file__, 'baseline', '--case', 'W12', '--workspace-layout', layout,
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--pairs', '10', '--pair-quiet-load', '4', '--max-pairs', '16']
raise SystemExit(runner.main())
PY
    then
        cat "$logs/$layout.log"
    else
        result=$?
        printf '%s exited %s\n' "$layout" "$result"
        cat "$logs/$layout.log"
        failed=1
    fi
done
exit "$failed"
