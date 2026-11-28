#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w7-offline"
logs="$root/.work/tmp/w7-offline"
release="$root/.work/wt/mac-layer-release"
release_logs="$root/.work/tmp/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY CTRS_CPUS CTRS_MEMORY_MIB BUILDX_BUILDER
printf 'Waiting for the W7 revision 3 runtime receipt cohort.\n'
while [[ "$(ps -p 24176 -o lstart= | xargs)" == "Sun Nov 22 11:20:33 2026" ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse HEAD)" = 535cccf26f209d4d80f84d274cfc9cac96060967
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$release_logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
scratch=$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$release_logs/run.log")
test -d "$scratch/engines/ctrs-warm"
assets="$root/bench/native/fixtures/w7"
printf '%s  %s\n' \
    f4b71df3c78e4cf752ca6fb6ebc4b025f7ea6a5ca5c48fea75f8a1fdb4c7d721 "$assets/hyperfine-2.0.0.tar.gz" \
    302ad436c3dc14fd0d1b19d4572ef8d62b146bcd94b505f3c2521f701e2e7a2a "$assets/httpie-3.2.4.tar.gz" | shasum -a 256 -c
cp "$assets"/{hyperfine-2.0.0,httpie-3.2.4}.tar.gz "$lane/bench/native/fixtures/w7/"
test -z "$(git -C "$lane" status --porcelain)"
python3 "$lane/bench/native/fixtures/w7/httpie/prepare_wheels.py" > "$logs/wheelhouse.json"
jaq -e '(.files | length) == 15 and .lock_sha256 == "321ffcf392383c35e0c3101516233a0e26c684a1a5749a967bbeea4e379d52ec"' "$logs/wheelhouse.json"
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
run_condition() {
    local pairs=$1 limit=$2
    python3 - "$root" "$release" "$scratch" "$pairs" "$limit" <<'PY'
from pathlib import Path
import sys
import runner

root, release, scratch = map(Path, sys.argv[1:4])
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
sys.argv = [runner.__file__, 'baseline', '--case', 'W7', '--driver', 'default',
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--pairs', sys.argv[4], '--pair-quiet-load', '4', '--max-pairs', sys.argv[5]]
raise SystemExit(runner.main())
PY
}
run_condition 1 2 2>&1 | tee "$logs/admission.log"
admission=$(awk '/^results: / {sub(/^results: /, ""); print}' "$logs/admission.log")
jaq -se 'group_by(.pair_id) | any(length == 2 and all(.correctness.ok and
    .validation_errors == [] and .correctness.checks.runtime_same_across_cache_states)
    and all(.metrics.fixture_version == "w7-v4-offline-httpie" and
    .workload_params.httpie_wheel_lock_sha256 == "321ffcf392383c35e0c3101516233a0e26c684a1a5749a967bbeea4e379d52ec")
    and .[0].paired_inputs == .[1].paired_inputs)' "$admission"
run_condition 10 16 2>&1 | tee "$logs/cohort.log"
