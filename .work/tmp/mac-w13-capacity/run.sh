#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-w13-capacity"
logs="$root/.work/tmp/mac-w13-capacity"
release="$root/.work/wt/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET CTRS_CPUS CTRS_MEMORY_MIB
before='Sun Nov 22 14:45:31 2026'
[[ "$(ps -p 71408 -o command= | xargs)" == 'zsh .work/tmp/mac-w10-refusal50/run.sh' ]]
[[ "$(ps -p 71408 -o lstart= | xargs)" == "$before" ]]
printf 'Waiting for the native serial queue before the W13 endpoint-capacity proofs.\n'
while [[ "$(ps -p 71408 -o lstart= | xargs)" == "$before" &&
         "$(ps -p 71408 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 8c1c25d ]]
test -z "$(git -C "$lane" status --porcelain)"
scratch="$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$root/.work/tmp/mac-layer-release/run.log")"
test -d "$scratch/engines/ctrs-warm"
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$release/target/release/ctrs"
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
perf-gate-ready -1 || true
failed=0
test ! -e "$logs/admissions.jsonl"
for transport in published-port container-to-container container-to-mac; do
    for direction in upload download; do
        for streams in 1 4; do
            stem="$logs/$transport-$direction-$streams"
            printf 'W13 %s %s %s stream(s)\n' "$transport" "$direction" "$streams"
            if python3 "$logs/run.py" "$root" "$release" "$scratch" "$stem.admission.log" \
                    "$transport" "$direction" "$streams" 1 >"$stem.admission.log" 2>&1 &&
                python3 "$logs/run.py" "$root" "$release" "$scratch" "$stem.admission.log" \
                    "$transport" "$direction" "$streams" verify >"$stem.admission.json"; then
                cat "$stem.admission.json" >>"$logs/admissions.jsonl"
                if jaq -e '.measurements | all(.[]; .tool_limited_attempts == 0)' "$stem.admission.json"; then
                    printf 'W13 capacity admitted on both engines.\n'
                    python3 "$logs/run.py" "$root" "$release" "$scratch" "$stem.cohort.log" \
                        "$transport" "$direction" "$streams" 10 >"$stem.cohort.log" 2>&1 || failed=1
                else
                    printf 'W13 tool-limited on at least one engine.\n'
                fi
            else
                failed=1
                printf 'W13 capacity admission failed. See %s.admission.log\n' "$stem"
            fi
        done
    done
done
perf-gate-ready -1 || true
exit "$failed"
