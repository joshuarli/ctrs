#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w1-cold-start"
logs="$root/.work/tmp/w1-cold-start"
release="$root/.work/wt/mac-layer-release"
release_logs="$root/.work/tmp/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY CTRS_CPUS CTRS_MEMORY_MIB BUILDX_BUILDER
printf 'Waiting for the serial Mac campaign queue before the cold W1 admission.\n'
while [[ "$(ps -p 15890 -o lstart= | xargs)" == "Sun Nov 22 11:05:02 2026" ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse HEAD)" = 2e5fb820a3359b95d582e79de5396b10b33fcd7e
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$release_logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
test -d "$root/.work/native-perf/inputs/w8-portfolio-v6/layout"
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
python3 - "$root" "$release" <<'PY' | tee "$logs/trial.json"
from pathlib import Path
import sys
import runner

root, release = map(Path, sys.argv[1:3])
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
sys.argv = [runner.__file__, 'run', '--case', 'W1', '--engine', 'ctrs', '--state', 'cold', '--cold']
raise SystemExit(runner.main())
PY
jaq -e '.ok and .errors == [] and .metrics.cold_daemon_ready_s > 0
    and .metrics.cold_roundtrip_s > .metrics.cold_daemon_ready_s
    and .metrics.db_restart_to_verified_s > 0' "$logs/trial.json"
perf-gate-ready -1
