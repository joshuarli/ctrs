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
release_waiter=81487
release_waiter_start="Sun Nov 22 10:05:52 2026"
old_group=79285
old_started="Sun Nov 22 10:01:27 2026"
test "$(ps -p "$release_waiter" -o lstart= | xargs)" = "$release_waiter_start"
test "$(ps -p "$release_waiter" -o command= | xargs)" = "zsh .work/tmp/w12-v2-full-bind/after-release.sh"
test "$(ps -p "$old_group" -o lstart= | xargs)" = "$old_started"
test "$(ps -p "$old_group" -o command= | xargs)" = "zsh .work/tmp/mac-layer-release/after-w6.sh"
test "$(ps -p "$old_group" -o pgid= | xargs)" = "$old_group"
test "$(ps -p 28024 -o ppid= | xargs)" = "28023"
test "$(ps -p 28023 -o ppid= | xargs)" = "$old_group"
for wrapper in 30508 30530 30689; do
    test "$(ps -p "$wrapper" -o ppid=,comm= | xargs)" = "28024 kache"
done
kill -STOP "$release_waiter"
[[ "$(ps -p "$release_waiter" -o state= | xargs)" == T* ]]
printf 'Held W12 waiter %s during the release build retry.\n' "$release_waiter"
/bin/kill -TERM -- "-$old_group"
for attempt in {1..10}; do
    if ! ps -axo pgid=,state= | awk -v group="$old_group" '$1 == group && $2 !~ /^Z/ {live=1} END {exit !live}'; then
        break
    fi
    sleep 1
done
if ps -axo pgid=,state= | awk -v group="$old_group" '$1 == group && $2 !~ /^Z/ {live=1} END {exit !live}'; then
    printf 'The original release process group is still active.\n' >&2
    exit 1
fi
printf 'Retrying the signed build and W8 checks with the host Rust wrapper disabled.\n'
test "$(git -C "$lane" rev-parse --short HEAD)" = 99db1aa
test -z "$(git -C "$lane" status --porcelain)"
mkdir -p "$lane/guest/out"
test -s "$lane/guest/out/Image"
test -s "$lane/guest/out/data.img"
(
    cd "$lane"
    export CARGO_TARGET_DIR="$lane/target" CARGO_ENCODED_RUSTFLAGS="" RUSTC_WRAPPER=""
    cargo test -p ctrs --bin ctrs daemon::vmlink::tests
    cargo xtask all
    codesign --verify --strict --verbose=2 target/release/ctrs
    codesign --display --xml --entitlements - target/release/ctrs > "$logs/entitlements.plist"
    test "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.security.virtualization' "$logs/entitlements.plist")" = true
    shasum -a 256 target/release/ctrs guest/out/{Image,initramfs.cpio}
) 2>&1 | tee "$logs/build-retry.log"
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
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
test "$(ps -p "$release_waiter" -o lstart= | xargs)" = "$release_waiter_start"
[[ "$(ps -p "$release_waiter" -o state= | xargs)" == T* ]]
printf 'Release controls passed. Resuming W12 waiter %s.\n' "$release_waiter"
kill -CONT "$release_waiter"
