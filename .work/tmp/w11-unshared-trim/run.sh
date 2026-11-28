#!/bin/zsh
set -euo pipefail
root=$PWD
logs="$root/.work/tmp/w11-unshared-trim"
lane="$root/.work/wt/w8-allocation-metadata"
release="$root/.work/wt/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET
expected_cmd='zsh .work/tmp/w12-inode-cap/after-w10.sh'
expected_start='Sun Nov 22 12:10:22 2026'
[[ "$(ps -p 50962 -o command= | xargs)" == "$expected_cmd" ]]
[[ "$(ps -p 50962 -o lstart= | xargs)" == "$expected_start" ]]
printf 'Waiting for W12 inode-cap to finish before the unshared W11 storage diagnostic.\n'
while [[ "$(ps -p 50962 -o lstart= | xargs)" == "$expected_start" &&
         "$(ps -p 50962 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse HEAD)" == "$(cat "$logs/source.sha")" ]]
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
perf-gate-ready -1
export CTRS_CPUS=9 CTRS_MEMORY_MIB=8192 CTRS_GUEST_DIR="$release/guest/out"
export PYTHONPATH="$lane/bench/native"
scratch=$(mktemp -d "$TMPDIR/w11unshared.XXXXXX")
receipt="$logs/growth.log"
printf 'Fresh W11 store %s\n' "$scratch/engine"
python3 - "$root" "$release" "$scratch" > "$receipt" 2>&1 <<'PY'
from pathlib import Path
import sys
import time

from diagnostics import mixed_pilot
import runner

root, release, scratch = map(Path, sys.argv[1:])
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
deadline = time.time() + 420
sys.argv = [mixed_pilot.__file__, '--portfolio-layout', str(runner.WORK / 'inputs/w8-portfolio-v6/layout'),
            '--worker-layout', str(runner.WORK / 'inputs/w11-worker-v5/layout'),
            '--ctrs-binary', str(release / 'target/release/ctrs'), '--engines', 'ctrs',
            '--work-deadline-epoch', str(deadline), '--drain-deadline-epoch', str(deadline + 180),
            '--cleanup-deadline-epoch', str(deadline + 360), '--resource-observation-seconds', '32',
            '--ctrs-root', str(scratch / 'engine')]
raise SystemExit(mixed_pilot.main())
PY
cat "$receipt"
growth=$(awk '/^RESULTS / {print $2}' "$receipt")
[[ "$growth" == "$root"/.work/native-perf/results/w11-mixed-* ]]
jaq -e '.status == "passed" and .cleanup_errors == []' "$growth/driver-result.json"
shasum -a 256 "$growth/trials.jsonl"
python3 "$logs/trim.py" "$lane" "$release" "$growth" "$scratch" "$logs"
