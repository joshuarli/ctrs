#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w11-lifecycle"
logs="$root/.work/tmp/mac-w11-storage-attribution"
release="$root/.work/wt/mac-layer-release"
worker_receipt="$root/.work/native-perf/results/w11-mixed-20261122T091336-64f6/orbstack/resource-plan.json"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY CTRS_SOCKET CTRS_DATA_DIR CTRS_STATE_DIR BUILDX_BUILDER
started='Sun Nov 22 14:48:04 2026'
[[ "$(ps -p 73663 -o command= | xargs)" == 'zsh .work/tmp/mac-w13-capacity/run.sh' ]]
[[ "$(ps -p 73663 -o lstart= | xargs)" == "$started" ]]
printf 'Waiting for the native serial queue before W11 guest storage attribution.\n'
while [[ "$(ps -p 73663 -o lstart= | xargs)" == "$started" &&
         "$(ps -p 73663 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == ae96711 ]]
test -z "$(git -C "$lane" status --porcelain)"
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$release/target/release/ctrs"
jaq -e '.owned_files | length == 2 and all(type == "string")' "$worker_receipt"
backings=("${(@f)$(jaq -r '.owned_files[]' "$worker_receipt")}")
private=$(mktemp -d "$TMPDIR/w11sa.XXXXXX")
export CTRS_CPUS=9 CTRS_MEMORY_MIB=8192 CTRS_GUEST_DIR="$release/guest/out"
export PYTHONPATH="$lane/bench/native:$lane/bench/native/diagnostics"
perf-gate-ready -1 || true
failed=0
for engine in ctrs orbstack; do
    if python3 "$logs/run.py" "$root" "$release" "$private/ctrs" "$engine" "${backings[@]}" >"$logs/$engine.log" 2>&1; then
        outcome="$(awk '/^RESULTS / {sub(/^RESULTS /, ""); print}' "$logs/$engine.log")"
        jaq -e '.correctness.ok and .correctness.checks.same_service_processes and
                (.cycles | length >= 6) and all(.cycles[]; .exact_state)' "$outcome/$engine/result.json" || failed=1
        printf 'W11 storage samples on %s: %s\n' "$engine" "$outcome"
    else
        failed=1
        printf 'W11 storage attribution on %s exited with an error.\n' "$engine"
    fi
done
perf-gate-ready -1 || true
exit "$failed"
