#!/bin/zsh
set -euo pipefail
root=$PWD
logs="$root/.work/tmp/w2-ttwu-queue"
lane="$root/.work/wt/w2-private-trace"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET CTRS_CPUS CTRS_MEMORY_MIB
rg -Fx 'Built both W2 kernels with identical configuration.' "$logs/build.log"
[[ "$(git -C "$lane" rev-parse --short HEAD)" == 45b7c6d ]]
test -z "$(git -C "$lane" status --porcelain)"
binary="$root/target/release/ctrs"
printf '%s  %s\n' \
    d59eff1a7f5576a7d49e6e5edf0d5d64740fdc0f49c8e4729ce344d08c534796 "$binary" \
    fbed2ff9c71d46718d9e55993e54cfab0ee72b349dcd9cfc6f735a310ab6954d "$root/guest/out/initramfs.cpio" \
    d93230facd264a2f4e17700eebd9728208fe75ee3038679a5cd154105394efd0 "$logs/out/stock/Image" \
    20cab022539ac54d4f4bf2385e53b989168126d99da75b4800cce2887f2a385f "$logs/out/no-queue/Image" | shasum -a 256 -c
codesign --verify --strict "$binary"
agent-disk-pressure status
for mode in stock no-queue; do
    test ! -e "$logs/out/$mode/data.img"
    cp -c "$root/guest/out/data.img" "$logs/out/$mode/data.img"
    cp "$root/guest/out/initramfs.cpio" "$logs/out/$mode/initramfs.cpio"
done
deadline=$(( $(date +%s) + 600 ))
until perf-gate-ready -1; do
    [[ $(date +%s) -lt $deadline ]]
    sleep 15
done
private=$(mktemp -d "$TMPDIR/w2tt.XXXXXX")
printf 'Private W2 queue comparison store %s\n' "$private"
export PYTHONPATH="$lane/bench/native"
exec python3 "$logs/compare.py" "$root" "$logs" "$private" "$binary"
