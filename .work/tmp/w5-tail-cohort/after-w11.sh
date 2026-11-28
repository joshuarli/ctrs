#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w5-tails"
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
printf 'Waiting for the Mac release, W12 and W11 diagnostics.\n'
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 81487 "Sun Nov 22 10:05:52 2026"
wait_for_process 82321 "Sun Nov 22 10:07:33 2026"
test "$(git -C "$lane" rev-parse HEAD)" = a6de6219662946b2be61cb4fd6ad9da0843d871d
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$release_logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
scratch=$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$release_logs/run.log")
test -d "$scratch/engines/ctrs-warm"
spec="$lane/bench/native/fixtures/w5-v2/workload.json"
version=$(jaq -er '.source.version' "$spec")
source="$root/.work/native-perf/inputs/marked-$version.tar.gz"
printf '%s  %s\n' "$(jaq -er '.source.sha256' "$spec")" "$source" | shasum -a 256 --check
mkdir -p "$scratch/inputs"
cp -p "$source" "$scratch/inputs/"
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
python3 - "$root" "$release" "$scratch" "$source" <<'PY'
from pathlib import Path
import sys
import tempfile
import runner
import watch_loop

root, release, scratch, source = map(Path, sys.argv[1:5])
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
runner.DOCKER = runner.find_docker()
with tempfile.TemporaryDirectory(dir=scratch, prefix='w5-image-') as directory:
    archive = Path(directory) / 'marked.tar'
    for name in ('orbstack', 'ctrs'):
        engine = runner.Engine(name, 'w5-common-image', resource_lane='installed-default')
        try:
            engine.ensure_up()
            watch_loop.prepare_shared_image(engine, source, archive)
        finally:
            engine.stop()
    print('Shared W5 image archive SHA-256', runner.sha256_file(archive))

sys.argv = [runner.__file__, 'baseline', '--case', 'W5', '--watch-edits', str(watch_loop.MIN_TAIL_EDITS),
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--pairs', '10', '--pair-quiet-load', '4', '--max-pairs', '16']
raise SystemExit(runner.main())
PY
