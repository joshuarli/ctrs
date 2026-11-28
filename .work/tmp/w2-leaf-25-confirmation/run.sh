#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w2-leaf-25"
run_dir="$root/.work/tmp/w2-leaf-25-confirmation"
archive="$root/.work/tmp/w2-profiler-build/candidate.8XnC31/first/native-tools.tar.gz"
refs="$root/.work/tmp/w2-leaf-25-proof/refs.json"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset CTRS_CPUS CTRS_MEMORY_MIB CTRS_SOCKET DOCKER_HOST DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
test "$(git -C "$lane" rev-parse HEAD)" = 3d0a12401f56623ec1f308b51d7ba2e78d2db89d
test -z "$(git -C "$lane" status --porcelain)"
tail_pid=65889
tail_start='Sun Nov 22 12:38:45 2026'
[[ "$(ps -p "$tail_pid" -o command= | xargs)" == 'zsh .work/tmp/w11-unshared-trim/run.sh' ]]
[[ "$(ps -p "$tail_pid" -o lstart= | xargs)" == "$tail_start" ]]
printf 'Waiting for the W11 fresh-disk trim diagnostic before the ten 25 Hz blocks.\n'
while [[ "$(ps -p "$tail_pid" -o lstart= | xargs)" == "$tail_start" &&
         "$(ps -p "$tail_pid" -o state= | xargs)" != Z* ]]; do
    sleep 10
done
shasum -a 256 -c "$run_dir/artifacts.sha256"
codesign --verify --strict "$root/target/release/ctrs"
admission=$(awk '/^RESULTS / {print $2}' "$root/.work/tmp/w2-leaf-25-proof/run.log")
[[ "$admission" == "$root"/.work/native-perf/results/w2-guest-client-cpu-leaf-25-* ]]
python3 - "$lane" "$admission" <<'PYTHON'
from pathlib import Path
import sys

sys.path.insert(0, str(Path(sys.argv[1]) / 'bench/native/diagnostics'))
from w2_observer_report import block_ratios

block_ratios(Path(sys.argv[2]), 1, None)
PYTHON
perf-gate-ready -1
export CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native:$lane/bench/native/diagnostics"
block_dirs=()
for block in {1..10}; do
    if (( block % 2 == 1 )); then
        modes=off,on
        engines=ctrs,orbstack
    else
        modes=on,off
        engines=orbstack,ctrs
    fi
    printf 'block %d/10 %s %s\n' "$block" "$modes" "$engines"
    log="$run_dir/block-$block.log"
    if python3 - "$root" "$archive" "$refs" "$modes" "$engines" >"$log" 2>&1 <<'PY'
from pathlib import Path
import sys
import runner
import syscall_pilot

root = Path(sys.argv[1])
archive, refs, modes, engines = sys.argv[2:]
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
sys.argv = [str(Path(syscall_pilot.__file__)), '--tools-archive', archive,
            '--image-refs', refs, '--ctrs-binary', str(root / 'target/release/ctrs'),
            '--profile-kind', 'cpu-leaf-25', '--client-location', 'guest',
            '--operations', '50000', '--concurrency', '8',
            '--mode-order', modes, '--engines', engines]
syscall_pilot.main()
PY
    then
        cat "$log"
        dir=$(awk '/^RESULTS / {print $2}' "$log")
        [[ "$dir" == "$root"/.work/native-perf/results/w2-guest-client-cpu-leaf-25-* ]]
        block_dirs+=("$dir")
        python3 - "$lane" "${block_dirs[@]}" <<'PYTHON'
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(sys.argv[1]) / 'bench/native/diagnostics'))
from w2_observer_report import assess

report = assess([Path(path) for path in sys.argv[2:]])
print(json.dumps(report, indent=2))
if report['rejected_blocks']:
    raise SystemExit(1)
PYTHON
    else
        result=$?
        cat "$log"
        exit "$result"
    fi
done
perf-gate-ready -1
python3 "$lane/bench/native/diagnostics/w2_observer_report.py" "${block_dirs[@]}" >"$run_dir/report.json"
