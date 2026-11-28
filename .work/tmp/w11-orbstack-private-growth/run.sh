#!/bin/zsh
set -euo pipefail
root=$PWD
logs="$root/.work/tmp/w11-orbstack-private-growth"
lane="$root/.work/wt/w8-allocation-metadata"
release="$root/.work/wt/mac-layer-release"
previous="$root/.work/native-perf/results/w11-mixed-20261122T122344-a9fc"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET
tail_started='Sun Nov 22 12:45:34 2026'
[[ "$(ps -p 70006 -o command= | xargs)" == 'zsh .work/tmp/w14-buffered-modes/run.sh' ]]
[[ "$(ps -p 70006 -o lstart= | xargs)" == "$tail_started" ]]
printf 'Waiting for the W14 buffered cohorts before rerunning OrbStack W11 private allocation.\n'
while [[ "$(ps -p 70006 -o lstart= | xargs)" == "$tail_started" &&
         "$(ps -p 70006 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse --short HEAD)" = aba1516
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
printf '%s  %s\n' \
    b4e684c256ca6eaaedc64cf054ffb2901699a0ae42e4f2dd0d495636bd46f947 "$previous/trials.jsonl" \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
jaq -ce '.resources.cycle_growth.observations[-1].allocation.files |
    map({path,device,inode}) | select(length == 2)' "$previous/trials.jsonl" > "$logs/owned-files.json"
perf-gate-ready -1
export CTRS_CPUS=9 CTRS_MEMORY_MIB=8192 CTRS_GUEST_DIR="$release/guest/out"
export PYTHONPATH="$lane/bench/native"
python3 - "$root" "$release" "$logs" <<'PY'
import json
from pathlib import Path
import sys
import time

from diagnostics import mixed_pilot
import resource_cells
import runner

root, release, logs = map(Path, sys.argv[1:])
expected = json.loads((logs / 'owned-files.json').read_text())
paths = [row['path'] for row in expected]
sample = resource_cells.allocation_snapshot(paths, include_private=True)
identities = [{key: row[key] for key in ('path', 'device', 'inode')} for row in sample['files']]
if sample['status'] != 'ok' or sample['exclusive_allocation_status'] != 'ok' or identities != expected:
    raise ValueError('original OrbStack backing identities or private allocation are unavailable')
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
deadline = time.time() + 420
sys.argv = [mixed_pilot.__file__, '--portfolio-layout', str(runner.WORK / 'inputs/w8-portfolio-v6/layout'),
            '--worker-layout', str(runner.WORK / 'inputs/w11-worker-v5/layout'),
            '--ctrs-binary', str(release / 'target/release/ctrs'), '--engines', 'orbstack',
            '--work-deadline-epoch', str(deadline), '--drain-deadline-epoch', str(deadline + 180),
            '--cleanup-deadline-epoch', str(deadline + 360), '--resource-observation-seconds', '32']
for backing in paths:
    sys.argv.extend(('--orbstack-storage-file', backing))
raise SystemExit(mixed_pilot.main())
PY
