#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w12-watch-setup"
logs="$root/.work/tmp/w12-watch-setup"
release="$root/.work/wt/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET
previous_started='Sun Nov 22 13:37:41 2026'
[[ "$(ps -p 4378 -o command= | xargs)" == 'zsh .work/tmp/mac-storage-space/run.sh' ]]
[[ "$(ps -p 4378 -o lstart= | xargs)" == "$previous_started" ]]
printf 'Waiting for the Mac storage diagnostic before the W12 bind setup comparison.\n'
while [[ "$(ps -p 4378 -o lstart= | xargs)" == "$previous_started" &&
         "$(ps -p 4378 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 182ced1 ]]
test -z "$(git -C "$lane" status --porcelain)"
scratch="$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$root/.work/tmp/mac-layer-release/run.log")"
test -d "$scratch/engines/ctrs-warm"
spec="$lane/bench/native/fixtures/w12/workload.json"
printf '%s  %s\n' \
    "$(jaq -r .source.sha256 "$spec")" "$root/.work/tmp/kutt.tar.gz" \
    "$(jaq -r .prepared_image.archive_sha256 "$spec")" "$root/.work/tmp/w12-image.tar" \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$release/target/release/ctrs"
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
perf-gate-ready -1 || true
python3 "$logs/run.py" "$root" "$release" "$scratch"
perf-gate-ready -1 || true
