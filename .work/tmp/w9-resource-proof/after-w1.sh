#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w9-resources"
refs="$root/.work/native-perf/results/w8-common-20261122T072209-1171"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for W1 before retrying W9 with the common installed image.\n'
wait_for_process 66449 "Sun Nov 22 09:16:35 2026"
wait_for_process 66886 "Sun Nov 22 09:19:32 2026"
wait_for_process 67344 "Sun Nov 22 09:22:25 2026"
wait_for_process 68140 "Sun Nov 22 09:26:10 2026"
wait_for_process 68903 "Sun Nov 22 09:28:49 2026"
test -f "$root/.work/native-perf/pyramid/20261122T171635Z/summary.json"
test "$(git -C "$lane" rev-parse HEAD)" = 3ad2f5bfbc035f64f1ccd6af44138755b6be045e
test -z "$(git -C "$lane" status --porcelain)"
image_ref=$(jaq -er '.RepoDigests[0]' "$refs/ctrs/marked-image.json")
jaq -e --arg ref "$image_ref" '.RepoDigests | index($ref) != null' "$refs/orbstack/marked-image.json"
perf-gate-ready -1
export CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native"
python3 - "$root" "$image_ref" <<'PY'
from pathlib import Path
import sys
import runner

root = Path(sys.argv[1])
image_ref = sys.argv[2]
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = root / 'target/release/ctrs'
sys.argv = [str(Path(runner.__file__)), 'baseline', '--case', 'W9',
            '--image-ref', image_ref, '--a', 'ctrs', '--b', 'orbstack',
            '--resource-lane', 'installed-default', '--pairs', '1', '--pair-quiet-load', '4']
raise SystemExit(runner.main())
PY
