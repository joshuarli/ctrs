#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w10-recovery-inputs"
release="$root/.work/wt/mac-layer-release"
binary="$root/.work/wt/mac-w10-refusal50/target/release/ctrs"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET CTRS_CPUS CTRS_MEMORY_MIB CTRS_IDLE_SECS
previous=90343
previous_started='Sun Nov 22 20:28:25 2026'
[[ "$(ps -p "$previous" -o command= | xargs)" == 'zsh .work/tmp/w6-memory-midpoint/queue.sh' ]]
[[ "$(ps -p "$previous" -o lstart= | xargs)" == "$previous_started" ]]
printf 'Waiting for the serial queue through the W6 midpoint test.\n'
while [[ "$(ps -p "$previous" -o lstart= | xargs)" == "$previous_started" &&
         "$(ps -p "$previous" -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == ca24add ]]
test -z "$(git -C "$lane" status --porcelain)"
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
printf '%s  %s\n' \
    8d5dd573cd05b9e187187d23f9d63828144ca8424750e4d16fa8ce29136663ea "$binary" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$CTRS_GUEST_DIR/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$CTRS_GUEST_DIR/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$binary"
agent-disk-pressure status
perf-gate-ready -1
scratch=$(mktemp -d "$TMPDIR/w10orb.XXXXXX")
exec python3 - "$root" "$binary" "$scratch" <<'PY'
from pathlib import Path
import sys

import runner

root, binary, scratch = map(Path, sys.argv[1:])
runner.CTRS_BIN = binary
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.DOCKER = runner.find_docker()
runner.clone_warm_engine(scratch / 'engines/ctrs-warm', source=root / '.work/native-perf/engines/ctrs-warm')
sys.argv = [runner.__file__, 'baseline', '--case', 'W10', '--interrupt-service', 'api',
            '--a', 'ctrs', '--b', 'orbstack', '--resource-lane', 'installed-default',
            '--pairs', '10', '--max-pairs', '16', '--pair-quiet-load', '4', '--seed', '7']
raise SystemExit(runner.main())
PY
