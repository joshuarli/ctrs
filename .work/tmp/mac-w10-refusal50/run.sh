#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w10-recovery-inputs"
candidate="$root/.work/wt/mac-w10-refusal50"
release="$root/.work/wt/mac-layer-release"
logs="$root/.work/tmp/mac-w10-refusal50"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_HOST DOCKER_CONTEXT DOCKER_TLS_VERIFY CTRS_SOCKET CTRS_CPU CTRS_CPUS CTRS_MEMORY_MIB CTRS_LOG BUILDX_BUILDER
started='Sun Nov 22 18:55:22 2026'
[[ "$(ps -p 34632 -o command= | xargs)" == 'zsh .work/tmp/w6-balloon-reclaim/retry.sh' ]]
[[ "$(ps -p 34632 -o lstart= | xargs)" == "$started" ]]
printf 'Waiting for the W6 retry before the 250 ms vs 50 ms W10 comparison.\n'
while [[ "$(ps -p 34632 -o lstart= | xargs)" == "$started" &&
         "$(ps -p 34632 -o state= | xargs)" != Z* ]]; do
  sleep 10
done
[[ "$(git -C "$lane" rev-parse --short HEAD)" == ca24add ]]
[[ "$(git -C "$candidate" rev-parse --short HEAD)" == 63cd346 ]]
[[ "$(git -C "$release" rev-parse --short HEAD)" == 99db1aa ]]
for tree in "$lane" "$candidate" "$release"; do
    test -z "$(git -C "$tree" status --porcelain)"
done
[[ "$(git -C "$candidate" diff --name-only 99db1aa HEAD)" == crates/ctrs/src/daemon/ports.rs ]]
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
(
    cd "$candidate"
    export RUSTC_WRAPPER="" CARGO_ENCODED_RUSTFLAGS="" CARGO_TARGET_DIR="$candidate/target"
    cargo test -p ctrs --bin ctrs refusal
    cargo xtask host
) > "$logs/build-retry.log" 2>&1
for binary in "$release/target/release/ctrs" "$candidate/target/release/ctrs"; do
    codesign --verify --strict "$binary"
    codesign --display --xml --entitlements - "$binary" > "$logs/entitlements.plist"
    [[ "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.security.virtualization' "$logs/entitlements.plist")" == true ]]
done
shasum -a 256 "$release/target/release/ctrs" "$candidate/target/release/ctrs" > "$logs/binaries.sha256"
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
perf-gate-ready -1 || true
for count in 1 10; do
    scratch=$(mktemp -d "$TMPDIR/refusal.XXXXXX")
    python3 "$logs/compare.py" "$root" "$release" "$candidate" "$scratch" "$count" | tee "$logs/pairs-$count.log"
done
perf-gate-ready -1 || true
