#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w2-leaf-25"
common="$root/.work/native-perf/results/w8-common-20261122T072209-1171"
evidence="$root/.work/tmp/w2-leaf-25-proof"
archive="$root/.work/tmp/w2-profiler-build/candidate.8XnC31/first/native-tools.tar.gz"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the native queue before checking 25 Hz profile coverage.\n'
wait_for_process 73517 "Sun Nov 22 09:44:46 2026"
wait_for_process 74313 "Sun Nov 22 09:47:52 2026"
wait_for_process 74682 "Sun Nov 22 09:49:13 2026"
wait_for_process 74866 "Sun Nov 22 09:49:41 2026"
wait_for_process 76087 "Sun Nov 22 09:53:21 2026"
wait_for_process 77478 "Sun Nov 22 09:56:56 2026"
wait_for_process 78398 "Sun Nov 22 09:59:16 2026"
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 81487 "Sun Nov 22 10:05:52 2026"
wait_for_process 82321 "Sun Nov 22 10:07:33 2026"
wait_for_process 84287 "Sun Nov 22 10:11:26 2026"
test "$(git -C "$lane" rev-parse HEAD)" = 3d0a12401f56623ec1f308b51d7ba2e78d2db89d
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
printf '%s  %s\n' d59eff1a7f5576a7d49e6e5edf0d5d64740fdc0f49c8e4729ce344d08c534796 "$root/target/release/ctrs" | shasum -a 256 --check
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
            '--profile-kind', 'cpu-leaf-25', '--client-location', 'guest',
            '--operations', '50000', '--concurrency', '8']
syscall_pilot.main()
PY
perf-gate-ready -1
