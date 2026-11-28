#!/bin/sh
set -eu
export KVER=6.18.58 KARCH=arm64 DEBIAN_FRONTEND=noninteractive
export KBUILD_BUILD_TIMESTAMP='2026-11-22 00:00:00 UTC' KBUILD_BUILD_USER=ctrs KBUILD_BUILD_HOST=paired-kernel KBUILD_BUILD_VERSION=1
mkdir -p /build /out/stock /out/no-queue
cd /build
curl -fsSL 'https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.58.tar.xz' -o linux-6.18.58.tar.xz
printf '%s  %s\n' 069b19f9032c4dac8149ae4b6520c35debca0f42a9f6d52ee55ba6ca9b818013 linux-6.18.58.tar.xz | sha256sum -c
tar -xJf linux-6.18.58.tar.xz
rm -- linux-6.18.58.tar.xz
sh /src/build.sh
mv /out/Image /out/.config /out/stock/
dpkg-query -W build-essential gcc binutils flex bison libelf-dev gcc-14 > /out/packages.txt
cd /build/linux-6.18.58
cp kernel/sched/features.h /out/stock/features.h
python3 - <<'PY'
from pathlib import Path

path = Path("kernel/sched/features.h")
old = b"SCHED_FEAT(TTWU_QUEUE, true)"
source = path.read_bytes()
assert source.count(old) == 1
path.write_bytes(source.replace(old, b"SCHED_FEAT(TTWU_QUEUE, false)"))
PY
make -s -j"$(nproc)" ARCH=arm64 Image
cp arch/arm64/boot/Image .config kernel/sched/features.h /out/no-queue/
cmp /out/stock/.config /out/no-queue/.config
sha256sum /out/stock/Image /out/no-queue/Image /out/stock/.config
