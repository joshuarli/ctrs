#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w2-leaf-macos"
run_dir="$root/.work/tmp/w2-leaf-confirmation"
archive="$root/.work/tmp/w2-profiler-build/candidate.8XnC31/first/native-tools.tar.gz"
refs="$root/.work/tmp/w2-leaf-admission/refs.json"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
test "$(git -C "$lane" rev-parse HEAD)" = 44e542fad9d74dfff48f187592789c5722ac5472
test -z "$(git -C "$lane" status --porcelain)"
perf-gate-ready -1
export CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native:$lane/bench/native/diagnostics"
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
            '--profile-kind', 'cpu-leaf', '--client-location', 'guest',
            '--operations', '50000', '--concurrency', '8',
            '--mode-order', modes, '--engines', engines]
syscall_pilot.main()
PY
    then
        cat "$log"
    else
        result=$?
        cat "$log"
        exit "$result"
    fi
done
perf-gate-ready -1
