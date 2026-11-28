#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-storage-space"
logs="$root/.work/tmp/mac-storage-space"
release="$root/.work/wt/mac-layer-release"
full="$root/.work/wt/mac-w3v4-full-sync"
portfolio="$root/.work/native-perf/inputs/w8-portfolio-v6/portfolio.tar"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET
previous_started='Sun Nov 22 13:28:41 2026'
[[ "$(ps -p 96812 -o command= | xargs)" == 'zsh .work/tmp/w11-orbstack-private-growth/run.sh' ]]
[[ "$(ps -p 96812 -o lstart= | xargs)" == "$previous_started" ]]
printf 'Waiting for the OrbStack W11 repeat before the bounded ctrs storage diagnostics.\n'
while [[ "$(ps -p 96812 -o lstart= | xargs)" == "$previous_started" &&
         "$(ps -p 96812 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 734f867 ]]
test -z "$(git -C "$lane" status --porcelain)"
[[ "$(git -C "$full" rev-parse --short HEAD)" == 8a233fe ]]
[[ "$(git -C "$release" rev-parse --short HEAD)" == 99db1aa ]]
shasum -a 256 -c "$root/.work/tmp/mac-w3v4-full-sync/binaries.sha256"
printf '%s  %s\n' \
    8c2d09449cbc4002735068c825eb23a51ed3dd4f0fd44e7b9a12ff8291fb1cd7 "$portfolio" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
for binary in "$release/target/release/ctrs" "$full/target/release/ctrs"; do
    codesign --verify --strict "$binary"
done
export PYTHONPATH="$lane/bench/native"
exec python3 "$logs/schedule.py" "$lane" "$release/guest/out" "$release/target/release/ctrs" "$full/target/release/ctrs" "$portfolio"
