#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w6-memory-midpoint"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET CTRS_CPUS CTRS_MEMORY_MIB
previous=19907
previous_started='Sun Nov 22 21:30:30 2026'
[[ "$(ps -p "$previous" -o command= | xargs)" == 'zsh .work/tmp/w8-derived-load-retry/queue.sh' ]]
[[ "$(ps -p "$previous" -o lstart= | xargs)" == "$previous_started" ]]
printf 'Waiting for the serial queue through the last W8 admission.\n'
while [[ "$(ps -p "$previous" -o lstart= | xargs)" == "$previous_started" &&
         "$(ps -p "$previous" -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 34141a3 ]]
test -z "$(git -C "$lane" status --porcelain)"
export CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native"
binary="$root/target/release/ctrs"
printf '%s  %s\n' \
    d59eff1a7f5576a7d49e6e5edf0d5d64740fdc0f49c8e4729ce344d08c534796 "$binary" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$CTRS_GUEST_DIR/Image" \
    fbed2ff9c71d46718d9e55993e54cfab0ee72b349dcd9cfc6f735a310ab6954d "$CTRS_GUEST_DIR/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$binary"
agent-disk-pressure status
perf-gate-ready -1
scratch=$(mktemp -d "$TMPDIR/w6mc.XXXXXX")
exec python3 - "$root" "$binary" "$scratch" <<'PY'
from pathlib import Path
import shutil
import sys

import runner

root, binary, scratch = map(Path, sys.argv[1:])
available = shutil.disk_usage(root).free
print('W6 midpoint confirmation admission free bytes:', available, flush=True)
if available < 40 * 1024**3:
    raise SystemExit('W6 midpoint confirmation requires 40 GiB free')
runner.CTRS_BIN = binary
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.DOCKER = runner.find_docker()
runner.clone_warm_engine(scratch / 'engines/ctrs-warm', source=root / '.work/native-perf/engines/ctrs-warm')
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
sys.argv = [runner.__file__, 'baseline', '--case', 'W6', '--a', 'ctrs', '--b', 'ctrs',
            '--resource-lane', 'installed-default', '--candidate-memory-mib', '5632',
            '--pairs', '10', '--max-pairs', '16', '--pair-quiet-load', '4']
raise SystemExit(runner.main())
PY
