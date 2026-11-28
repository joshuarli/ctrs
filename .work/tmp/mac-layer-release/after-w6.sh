#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-layer-release"
logs="$root/.work/tmp/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the existing native queue before rebuilding the signed Mac artifacts.\n'
wait_for_process 73517 "Sun Nov 22 09:44:46 2026"
wait_for_process 74313 "Sun Nov 22 09:47:52 2026"
wait_for_process 74682 "Sun Nov 22 09:49:13 2026"
wait_for_process 74866 "Sun Nov 22 09:49:41 2026"
wait_for_process 76087 "Sun Nov 22 09:53:21 2026"
wait_for_process 77478 "Sun Nov 22 09:56:56 2026"
wait_for_process 78398 "Sun Nov 22 09:59:16 2026"
test "$(git -C "$lane" rev-parse --short HEAD)" = 99db1aa
test -z "$(git -C "$lane" status --porcelain)"
mkdir -p "$lane/guest/out"
cp -c "$root/guest/out/Image" "$root/guest/out/data.img" "$lane/guest/out/"
(
    cd "$lane"
    export CARGO_TARGET_DIR="$lane/target" CARGO_ENCODED_RUSTFLAGS=""
    cargo test -p ctrs --bin ctrs daemon::vmlink::tests
    cargo xtask all
    codesign --verify --strict --verbose=2 target/release/ctrs
    codesign -d --entitlements - target/release/ctrs
    shasum -a 256 target/release/ctrs guest/out/{Image,initramfs.cpio}
) 2>&1 | tee "$logs/build.log"
export CTRS_GUEST_DIR="$lane/guest/out" PYTHONPATH="$lane/bench/native:$lane/bench/native/diagnostics"
layout="$root/.work/native-perf/inputs/w8-portfolio-v6/layout"
scratch=$(mktemp -d "$root/.work/tmp/macw8.XXXXXX")
printf 'Isolated runtime store: %s\n' "$scratch"
mkdir -p "$scratch/results"
for workload in portfolio retained derived; do
    python3 - "$root" "$lane" "$layout" "$scratch" "$workload" 2>&1 <<'PY' | tee "$logs/$workload.log"
from pathlib import Path
import sys
import runner

root, lane, layout, scratch = map(Path, sys.argv[1:5])
workload = sys.argv[5]
runner.WORK = scratch
runner.RESULTS = scratch / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
binary = lane / 'target/release/ctrs'
if workload == 'portfolio':
    import registry_pilot
    sys.argv = [registry_pilot.__file__, '--layout', str(layout), '--ctrs-binary', str(binary),
                '--engines', 'ctrs']
    raise SystemExit(registry_pilot.main())

sys.argv = [runner.__file__, 'w8-cancel', '--engine', 'ctrs', '--layout', str(layout),
            '--ctrs-binary', str(binary), '--resource-lane', 'installed-default', '--content', workload]
raise SystemExit(runner.main())
PY
done
