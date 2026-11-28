#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-w12-build-receipts"
release="$root/.work/wt/mac-layer-release"
logs="$root/.work/tmp/mac-w12-build-receipts"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_HOST DOCKER_CONTEXT DOCKER_TLS_VERIFY CTRS_SOCKET CTRS_CPUS CTRS_MEMORY_MIB BUILDX_BUILDER
before='Sun Nov 22 14:50:37 2026'
[[ "$(ps -p 75980 -o command= | xargs)" == 'zsh .work/tmp/mac-w11-storage-attribution/run.sh' ]]
[[ "$(ps -p 75980 -o lstart= | xargs)" == "$before" ]]
printf 'Waiting for the Mac queue before proving the W12 build receipts.\n'
while [[ "$(ps -p 75980 -o lstart= | xargs)" == "$before" &&
         "$(ps -p 75980 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == b9d1cab ]]
test -z "$(git -C "$lane" status --porcelain)"
scratch="$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$root/.work/tmp/mac-layer-release/run.log")"
test -d "$scratch/engines/ctrs-warm"
spec="$lane/bench/native/fixtures/w12/workload.json"
printf '%s  %s\n' \
    "$(jaq -r .source.sha256 "$spec")" "$root/.work/tmp/kutt.tar.gz" \
    "$(jaq -r .prepared_image.archive_sha256 "$spec")" "$root/.work/tmp/w12-image.tar" \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$release/target/release/ctrs"
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
python3 - "$root" "$release" "$scratch" <<'PY' | tee "$logs/pair.log"
from pathlib import Path
import sys

import runner
import workspace

root, release, scratch = map(Path, sys.argv[1:])
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
workspace.INPUTS = root / '.work/tmp'
sys.argv = [runner.__file__, 'baseline', '--case', 'W12', '--workspace-layout', 'bind-source-volume-deps',
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--pairs', '1', '--pair-quiet-load', '4', '--max-pairs', '1']
raise SystemExit(runner.main())
PY
receipt="$(awk '/^results: / {sub(/^results: /, ""); print}' "$logs/pair.log")"
python3 - "$receipt" <<'PY'
from pathlib import Path
import json
import sys

import reporting
import workspace

path = Path(sys.argv[1])
rows = [json.loads(line) for line in path.read_text().splitlines()]
if len(rows) != 2 or {row['engine'] for row in rows} != {'ctrs', 'orbstack'}:
    raise ValueError('require a complete native W12 pair')
expected = workspace.source_contract()['receipts']
for row in rows:
    if row['workload_params'].get('build_output_receipt_version') != workspace.BUILD_OUTPUT_RECEIPT_VERSION:
        raise ValueError('W12 receipt version is missing')
    inputs = row['inputs']
    if ([inputs[key] for key in ('initial_output', 'warm_output', 'restored_output')] != [expected['base']] * 3 or
            inputs['changed_output'] != expected['changed'] or inputs['tests'] != expected['tests']):
        raise ValueError('W12 build outputs or tests differ from the fixture pins')
report = reporting.analyze(rows)
if len(report['cohorts']) != 1 or report['cohorts'][0]['valid_pairs'] != 1:
    raise ValueError(report['cohorts'][0]['rejections'])
print('Both engines recorded all four exact build outputs and test discovery.')
PY
shasum -a 256 "$receipt"
