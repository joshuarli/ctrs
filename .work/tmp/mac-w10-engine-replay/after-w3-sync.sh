#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-w10-engine-replay"
logs="$root/.work/tmp/mac-w10-engine-replay"
release="$root/.work/wt/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset CTRS_CPUS CTRS_MEMORY_MIB DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
printf 'Waiting for the native W3-v4 diagnostic to finish.\n'
while [[ "$(ps -p 45377 -o lstart= | xargs)" == "Sun Nov 22 11:58:16 2026" ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse HEAD)" = "$(cat "$logs/source.sha")"
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
printf '%s  %s\n' \
  10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
  19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
  fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
test -s "$root/.work/native-perf/inputs/w8-portfolio-v6/layout/index.json"
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
python3 - "$root" "$release" "$logs" <<'PY' | tee "$logs/outcome.json"
from pathlib import Path
import sys
import runner

root, release, logs = map(Path, sys.argv[1:])
runner.WORK = root / '.work/native-perf'
runner.RESULTS = logs / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
sys.argv = [runner.__file__, 'run', '--case', 'W10', '--engine', 'ctrs', '--state', 'warm',
            '--interrupt-service', 'engine', '--duration', '90', '--concurrency', '8', '--seed', '11']
raise SystemExit(runner.main())
PY
jaq -e '.ok and .errors == []' "$logs/outcome.json"
records=("$logs"/results/*/trials.jsonl)
test "${#records}" = 1
jaq -e '.correctness.ok and .correctness.checks.owned_engine_restarted
    and .correctness.checks.database_startup_auth_preserved
    and .correctness.checks.exact_persisted_items
    and .metrics.acknowledged_writes > 0 and .metrics.unexpected_errors == 0
    and .workload_params.resource_lane == "installed-default"' "$records[1]"
shasum -a 256 "$records[1]"
