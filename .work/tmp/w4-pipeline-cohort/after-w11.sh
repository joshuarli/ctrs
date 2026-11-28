#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w4-pipeline-cohort"
logs="$root/.work/tmp/w4-pipeline-cohort"
release="$root/.work/wt/mac-layer-release"
release_logs="$root/.work/tmp/mac-layer-release"
queue_logs="$root/.work/tmp/w10-recovery-cohorts"
archive="$queue_logs/w4-worker.tar"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the common worker archive and existing Mac queue.\n'
wait_for_process 77478 "Sun Nov 22 09:56:56 2026"
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 4805 "Sun Nov 22 10:46:49 2026"
test "$(git -C "$lane" rev-parse HEAD)" = 92840335796ee12a96f9f0673a38ffca2b56c887
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$release_logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
scratch=$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$release_logs/run.log")
test -d "$scratch/engines/ctrs-warm"
expected=$(awk '/^Common W4 worker archive SHA-256 / {print $NF}' "$queue_logs/queue.log")
printf '%s\n' "$expected" | rg -x '[a-f0-9]{64}'
printf '%s  %s\n' "$expected" "$archive" | shasum -a 256 -c
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
run_condition() {
    local action=$1
    python3 - "$root" "$release" "$scratch" "$archive" "$action" <<'PY'
import json
from pathlib import Path
import sys
import runner

root, release, scratch, archive = map(Path, sys.argv[1:5])
action = sys.argv[5]
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
runner.DOCKER = runner.find_docker()
if action == 'prepare':
    orb = runner.Engine('orbstack', 'w4-common-pipeline', resource_lane='installed-default')
    ctrs = runner.Engine('ctrs', 'w4-common-pipeline', resource_lane='installed-default')
    try:
        orb.ensure_up()
        ctrs.ensure_up()
        ctrs.sh(['image', 'load', '-i', str(archive)], timeout=180)
        results = {}
        for engine in (orb, ctrs):
            if engine.sh(['image', 'inspect', runner.W4_IMAGE], timeout=30, check=False).returncode:
                engine.sh(['pull', runner.W4_IMAGE], timeout=180)
            results[engine.name] = runner.pipeline_image_inputs(engine, runner.W4_LATENCY_IMAGE, runner.W4_IMAGE)
        if results['ctrs'][2] != results['orbstack'][2]:
            raise ValueError('preflight W4 worker or Redis inputs differ')
        print(json.dumps({'archive_sha256': runner.sha256_file(archive), 'images': results}, indent=2))
    finally:
        ctrs.stop()
    raise SystemExit(0)

limit = '2' if action == '1' else '16'
sys.argv = [runner.__file__, 'baseline', '--case', 'W4', '--a', 'ctrs', '--b', 'orbstack',
            '--resource-lane', 'installed-default', '--pairs', action, '--pair-quiet-load', '4',
            '--max-pairs', limit]
raise SystemExit(runner.main())
PY
}
run_condition prepare 2>&1 | tee "$logs/prepare.log"
run_condition 1 2>&1 | tee "$logs/admission.log"
admission=$(awk '/^results: / {sub(/^results: /, ""); print}' "$logs/admission.log")
jaq -se 'group_by(.pair_id) | any(length == 2 and
    all(.correctness.ok and .validation_errors == [] and
        .metrics.jobs_at_1 == 200 and .metrics.jobs_at_4 == 200 and .metrics.jobs_at_16 == 200) and
    .[0].paired_inputs == .[1].paired_inputs)' "$admission"
run_condition 10 2>&1 | tee "$logs/cohort.log"
