#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w2-observer-report"
common="$root/.work/native-perf/results/w8-common-20261122T072209-1171"
evidence="$root/.work/tmp/w2-outside-cpu-proof"
archive="$root/.work/tmp/w2-profiler-build/candidate.8XnC31/first/native-tools.tar.gz"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the existing observer, W9, W8 and W6 runs.\n'
wait_for_process 73517 "Sun Nov 22 09:44:46 2026"
wait_for_process 74313 "Sun Nov 22 09:47:52 2026"
wait_for_process 74682 "Sun Nov 22 09:49:13 2026"
wait_for_process 74866 "Sun Nov 22 09:49:41 2026"
test "$(git -C "$lane" rev-parse HEAD)" = bbe7b30599ad0985b8678ba728ddc54f3fe2c471
test -z "$(git -C "$lane" status --porcelain)"
for role in api postgres redis; do
    ref=$(jaq -er '.RepoDigests[0]' "$common/ctrs/$role-image.json")
    jaq -e --arg ref "$ref" '.RepoDigests | index($ref) != null' "$common/orbstack/$role-image.json"
done
jaq -n --slurpfile api "$common/ctrs/api-image.json" \
    --slurpfile db "$common/ctrs/postgres-image.json" \
    --slurpfile cache "$common/ctrs/redis-image.json" \
    '{api: $api[0].RepoDigests[0], postgres: $db[0].RepoDigests[0], redis: $cache[0].RepoDigests[0]}' \
    >"$evidence/refs.json"
perf-gate-ready -1
export CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native:$lane/bench/native/diagnostics"
python3 - "$root" "$archive" "$evidence/refs.json" <<'PY'
from pathlib import Path
import sys
import runner
import syscall_pilot

root = Path(sys.argv[1])
archive, refs = sys.argv[2:]
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
sys.argv = [str(Path(syscall_pilot.__file__)), '--tools-archive', archive,
            '--image-refs', refs, '--ctrs-binary', str(root / 'target/release/ctrs'),
            '--profile-kind', 'cpu-leaf', '--client-location', 'guest',
            '--operations', '50000', '--concurrency', '8']
syscall_pilot.main()
PY
perf-gate-ready -1
