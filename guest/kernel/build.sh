#!/bin/sh
# Builds ctrs's guest kernel: allnoconfig + ctrs.config, no modules.
# KARCH=arm64 (default): arm64 Image for Apple Silicon. KARCH=x86_64: a
# bzImage for Intel Macs, from ctrs.config without its Arm platform lines
# plus ctrs-x86_64.config, cross-compiled when the container is not x86-64.
# KPAGES=16k (arm64 only): the opt-in 16 KiB base-page kernel, from
# ctrs.config with its 4 KiB page line replaced by ctrs-16k.config.
set -eu
KVER="${KVER:-7.3.7}"
KARCH="${KARCH:-arm64}"
KPAGES="${KPAGES:-4k}"
case "$KARCH-$KPAGES" in
  *-4k) image=Image kconfig=.config ;;
  arm64-16k) image=Image-16k kconfig=.config-16k ;;
  *) echo "KPAGES must be 4k, or 16k for arm64" >&2; exit 1 ;;
esac
case "$KARCH" in
  x86_64|arm64) ;;
  *) echo "KARCH must be arm64 or x86_64" >&2; exit 1 ;;
esac
apk add --no-cache bc bison diffutils elfutils-dev findutils flex gawk linux-headers lz4 make pahole patch perl xz >/dev/null
cd /build
[ -f "linux-$KVER/Makefile" ] && [ -f "linux-$KVER/scripts/Kbuild.include" ] || { rm -rf "linux-$KVER"; curl -fsSL -o "linux-$KVER.tar.xz" "https://cdn.kernel.org/pub/linux/kernel/v${KVER%%.*}.x/linux-$KVER.tar.xz" && tar xJf "linux-$KVER.tar.xz" && rm "linux-$KVER.tar.xz"; }
cd "linux-$KVER"
# ctrs's kernel patches. On a cached tree, reverse them newest first (later
# patches change files earlier ones create), then apply them all in order.
set --
for p in /src/patches/*.patch; do
  set -- "$p" "$@"
done
for p in "$@"; do
  patch -p1 -R -s -f --dry-run < "$p" >/dev/null 2>&1 && patch -p1 -R -s < "$p"
done
for p in /src/patches/*.patch; do
  patch -p1 -s < "$p"
done
config=/src/ctrs.config
if [ "$KARCH" = x86_64 ]; then
  config=/tmp/ctrs-x86_64.all.config
  grep -vE '^CONFIG_(ARM|ARM64)_|^CONFIG_(RTC_DRV_PL031|PCI_HOST_GENERIC)=' /src/ctrs.config > "$config"
  cat /src/ctrs-x86_64.config >> "$config"
fi
if [ "$KPAGES" = 16k ]; then
  config=/tmp/ctrs-16k.all.config
  grep -vx 'CONFIG_ARM64_4K_PAGES=y' /src/ctrs.config > "$config"
  cat /src/ctrs-16k.config >> "$config"
fi
make -s ARCH="$KARCH" LLVM=1 allnoconfig KCONFIG_ALLCONFIG="$config"
missing=0
for line in $(grep -E '^CONFIG_[A-Z0-9_]+=y' "$config"); do
  grep -qx "$line" .config || { echo "MISSING: $line"; missing=1; }
done
[ "$missing" = 0 ] || { echo "some options were not applied (dependency not met)" >&2; exit 1; }
if [ "$KARCH" = x86_64 ]; then
  make -s -j"$(nproc)" ARCH=x86_64 LLVM=1 bzImage
  cp arch/x86/boot/bzImage .config /out/
  ls -la /out/bzImage
else
  make -s -j"$(nproc)" ARCH=arm64 LLVM=1 Image
  cp arch/arm64/boot/Image "/out/$image"
  cp .config "/out/$kconfig"
  ls -la "/out/$image"
fi
