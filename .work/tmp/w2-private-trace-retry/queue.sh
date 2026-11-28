#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w2-private-trace"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET CTRS_CPUS CTRS_MEMORY_MIB
pid=96732
started='Sun Nov 22 20:44:16 2026'
[[ "$(ps -p "$pid" -o command= | xargs)" == 'zsh .work/tmp/w11-trim-duration/queue.sh' ]]
[[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]
printf 'Waiting for the serial queue through the W11 trim cycle diagnostic.\n'
while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" &&
         "$(ps -p "$pid" -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 45b7c6d ]]
test -z "$(git -C "$lane" status --porcelain)"
export CTRS_GUEST_DIR="$root/guest/out"
export PYTHONPATH="$lane/bench/native:$lane/bench/native/diagnostics"
binary="$root/target/release/ctrs"
printf '%s  %s\n' \
    d59eff1a7f5576a7d49e6e5edf0d5d64740fdc0f49c8e4729ce344d08c534796 "$binary" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$CTRS_GUEST_DIR/Image" \
    fbed2ff9c71d46718d9e55993e54cfab0ee72b349dcd9cfc6f735a310ab6954d "$CTRS_GUEST_DIR/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$binary"
deadline=$(( $(date +%s) + 900 ))
until perf-gate-ready -1; do
    [[ $(date +%s) -lt $deadline ]]
    sleep 15
done
python3 - "$root" "$binary" <<'PY'
from pathlib import Path
import sys

import runner
import w2_wake_trace

root = Path(sys.argv[1])
runner.CTRS_BIN = Path(sys.argv[2])
runner.WORK = root / ".work/native-perf"
runner.RESULTS = runner.WORK / "results"
sys.argv = [w2_wake_trace.__file__, "--resource-lane", "installed-default",
            "--client-location", "guest", "--operations", "50000"]
raise SystemExit(w2_wake_trace.main())
PY
