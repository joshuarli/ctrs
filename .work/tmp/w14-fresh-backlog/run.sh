#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w14-buffered-frames"
release="$root/.work/wt/mac-layer-release"
release_logs="$root/.work/tmp/mac-layer-release"
logs="$root/.work/tmp/w14-fresh-backlog"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset CTRS_CPUS CTRS_MEMORY_MIB CTRS_SOCKET DOCKER_HOST DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
tail_start='Sun Nov 22 17:47:16 2026'
[[ "$(ps -p 69344 -o command= | xargs)" == 'zsh .work/tmp/w12-inode-descriptors/run.sh' ]]
[[ "$(ps -p 69344 -o lstart= | xargs)" == "$tail_start" ]]
printf 'Waiting for the Mac queue before the W14 backlog diagnostic.\n'
while [[ "$(ps -p 69344 -o lstart= | xargs)" == "$tail_start" &&
         "$(ps -p 69344 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse HEAD)" = ce5055587f9b7f609925f65eb8eb6b42e26a26b8
test -z "$(git -C "$lane" status --porcelain)"
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$release/target/release/ctrs"
scratch=$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$release_logs/run.log")
test -d "$scratch/engines/ctrs-warm"
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
exec python3 "$logs/probe.py" "$root" "$release" "$scratch" "$logs"
