#!/bin/zsh
set -euo pipefail
root=$PWD
logs="$root/.work/tmp/w11-trim-duration"
lane="$root/.work/wt/w8-allocation-metadata"
release="$root/.work/wt/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET
previous='Sun Nov 22 20:41:44 2026'
[[ "$(ps -p 95790 -o command= | xargs)" == 'zsh .work/tmp/w10-orbstack-confirmation/queue.sh' ]]
[[ "$(ps -p 95790 -o lstart= | xargs)" == "$previous" ]]
printf 'Waiting for the W10 OrbStack confirmation before comparing W11 trim cycles.\n'
while [[ "$(ps -p 95790 -o lstart= | xargs)" == "$previous" &&
         "$(ps -p 95790 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == aba1516 ]]
test -z "$(git -C "$lane" status --porcelain)"
export CTRS_CPUS=9 CTRS_MEMORY_MIB=8192 CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
binary="$release/target/release/ctrs"
seed="$root/.work/tmp/w11-unshared-trim/seed-private-disk.py"
supervisor="$lane/bench/native/durable_job.py"
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$binary" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$CTRS_GUEST_DIR/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$CTRS_GUEST_DIR/initramfs.cpio" \
    69fb877a5ef16810c078f3e8041e5de57c058dc19c596fd42db7f0bb5276050b "$seed" | shasum -a 256 -c
codesign --verify --strict "$binary"
perf-gate-ready -1 || true
for mode in sample trim; do
    scratch=$(mktemp -d "$TMPDIR/w11tc.XXXXXX")
    private="$scratch/e"
    python3 "$seed" "$CTRS_GUEST_DIR/data.img" "$private/data/vm/data.img" > "$logs/seed-$mode.json"
    jaq -e '.logical_content_matches and
        .source_sparse_sha256 == "9ded055a953c718b93b45432714ab8e0d4bb3528e5b439f6d157525dfaa76de8"' \
        "$logs/seed-$mode.json"
    python=$(command -v python3)
    python3 "$supervisor" receipt "$python" "$binary" "$CTRS_GUEST_DIR/Image" "$CTRS_GUEST_DIR/initramfs.cpio" \
        "$logs/run.py" "$seed" "$supervisor" "$lane/bench/native/diagnostics/storage_trim_guest.py" \
        "$lane/bench/native/diagnostics/mixed_pilot.py" "$lane/bench/native/mixed_cycle.py" \
        "$lane/bench/native/mixed_resources.py" "$lane/bench/native/resource_cells.py" \
        > "$logs/inputs-$mode.json"
    deadline=$(( $(date +%s) + 960 ))
    job="$logs/$mode-$deadline"
    python3 "$supervisor" launch --job "$job" --deadline-epoch "$deadline" --interrupt-grace-seconds 120 \
        --inputs "$logs/inputs-$mode.json" -- "$python" "$logs/run.py" "$root" "$release" "$private" "$mode"
    printf 'W11 trim cycle job %s\n' "$job"
    while [[ ! -s "$job/status.json" && $(date +%s) -le $((deadline + 130)) ]]; do
        sleep 5
    done
    jaq -e '.state == "exited" and .exit_code == 0 and .cleanup_complete' "$job/status.json"
    result=$(awk '/^RESULTS / {sub(/^RESULTS /, ""); print}' "$job/stdout")
    [[ "$result" == "$root"/.work/native-perf/results/w11-mixed-* ]]
    jaq -e '.status == "passed" and .cleanup_errors == [] and .error == null' "$result/driver-result.json"
    jaq -e '.correctness.ok and all(.cycles[]; .exact_state) and (.cycles|length >= 6) and
        .resources.cycle_growth.minimum_coverage_met and .resources.cycle_growth.exclusive_allocation.status == "ok"' "$result/trials.jsonl"
    for cycle in {0..5}; do
        jaq -e --arg mode "$mode" --argjson cycle "$cycle" '.operation == $mode and .cycle == $cycle' \
            "$result/ctrs/cycle-$cycle/trim-cycle.json"
        jaq -e 'length == 500' "$result/ctrs/cycle-$cycle/trim-retained-items.json"
    done
    printf 'Verified %s results %s\n' "$mode" "$result"
done
perf-gate-ready -1 || true
