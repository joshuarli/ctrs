#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-boundary"
logs="$root/.work/tmp/mac-boundary"
release="$root/.work/wt/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" CTRS_GUEST_DIR="$release/guest/out"
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY CTRS_SOCKET CTRS_DATA_DIR CTRS_STATE_DIR CTRS_TEST_VM_CRASH
previous_started='Sun Nov 22 14:06:10 2026'
[[ "$(ps -p 27881 -o command= | xargs)" == 'zsh .work/tmp/w6-balloon-reclaim/run.sh' ]]
[[ "$(ps -p 27881 -o lstart= | xargs)" == "$previous_started" ]]
printf 'Waiting for the native serial queue before the isolation conformance stage.\n'
while [[ "$(ps -p 27881 -o lstart= | xargs)" == "$previous_started" &&
         "$(ps -p 27881 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 7a34e6a ]]
test -z "$(git -C "$lane" status --porcelain)"
test ! -e "$lane/.work/tmp/isolation-data"
test ! -e "$lane/.work/tmp/isolation-home"
test ! -e "$lane/.work/tmp/isolation.sock"
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$lane/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$CTRS_GUEST_DIR/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$CTRS_GUEST_DIR/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$lane/target/release/ctrs"
export DOCKER_CONFIG="$logs/cli"
mkdir -p "$DOCKER_CONFIG"
rc=0
"$lane/conformance/isolation.sh" > "$logs/isolation.log" 2>&1 || rc=$?
printf 'isolation exit %s at %s\n' "$rc" "$(date -u +%FT%TZ)"
exit "$rc"
