#!/bin/sh
# Builds ctrs's guest kernel: allnoconfig + ctrs.config, no modules.
# KARCH=arm64 (default): the Image for Apple silicon. KPAGES=16k: its opt-in 16 KiB base-page
# kernel, from ctrs.config with its 4 KiB page line replaced by ctrs-16k.config. KARCH=x86_64:
# the vmlinux for XVMM on Linux, from ctrs.config without its Arm lines plus ctrs-x86_64.config.
# Run it through `cargo xtask kernel`: the host fetches the kernel tarball that
# sources.lock.json pins, checks its size and SHA-256, mounts it at /inputs and
# passes its version in KVER, so the lock is the only record of either.
set -eu
KVER="${KVER:?KVER is the pinned kernel version; run this through cargo xtask kernel}"
KPAGES="${KPAGES:-4k}"
KARCH="${KARCH:-arm64}"
case "$KARCH-$KPAGES" in
  arm64-4k) built=arch/arm64/boot/Image image=Image kconfig=.config ;;
  arm64-16k) built=arch/arm64/boot/Image image=Image-16k kconfig=.config-16k ;;
  x86_64-4k) built=vmlinux image=vmlinux-x86_64 kconfig=.config-x86_64 ;;
  *) echo "KARCH must be arm64 or x86_64, and KPAGES 4k, or 16k for arm64" >&2; exit 1 ;;
esac
# CTRS_KERNEL_PATCHES_ONLY=1 stops after the patches; the CTRS_KERNEL_* directories let a test
# run this step on a small tree. The container's paths are the defaults.
BUILD="${CTRS_KERNEL_BUILD:-/build}" INPUTS="${CTRS_KERNEL_INPUTS:-/inputs}" SRC="${CTRS_KERNEL_SRC:-/src}"
if [ -z "${CTRS_KERNEL_PATCHES_ONLY:-}" ]; then
  apk add --no-cache bc bison diffutils elfutils-dev findutils flex gawk linux-headers lz4 make pahole patch perl xz >/dev/null
fi
cd "$BUILD"
# ctrs's kernel patches. The cached tree keeps them applied, and a stamp beside it holds the
# digest of the series it has (names and text, in order). A tree that has another series is
# extracted again from the pristine tarball: a patch whose text changed cannot be reversed
# from its new text, and its forward apply fails on the old one (CTRS-256). A tree with no
# stamp, as after an interrupted patch step or from before the stamp, is extracted again too.
digest() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -d' ' -f1; }
series=$(for p in "$SRC"/patches/*.patch; do echo "${p##*/}"; cat "$p"; done | digest)
stamp="linux-$KVER.patches"
if [ ! -f "linux-$KVER/Makefile" ] || [ ! -f "linux-$KVER/scripts/Kbuild.include" ] || [ "$(cat "$stamp" 2>/dev/null)" != "$series" ]; then
  rm -rf "linux-$KVER" "$stamp"
  tar xJf "$INPUTS/linux-$KVER.tar.xz"
  cd "linux-$KVER"
  for p in "$SRC"/patches/*.patch; do
    patch -p1 -s < "$p"
  done
  cd "$BUILD"
  echo "$series" > "$stamp"
fi
[ -z "${CTRS_KERNEL_PATCHES_ONLY:-}" ] || exit 0
cd "linux-$KVER"
config="$SRC/ctrs.config"
if [ "$KPAGES" = 16k ]; then
  config=/tmp/ctrs-16k.all.config
  grep -vx 'CONFIG_ARM64_4K_PAGES=y' "$SRC/ctrs.config" > "$config"
  cat "$SRC/ctrs-16k.config" >> "$config"
fi
if [ "$KARCH" = x86_64 ]; then
  config=/tmp/ctrs-x86_64.all.config
  grep -vE '^CONFIG_(ARM|ARM64)_|^CONFIG_(RTC_DRV_PL031|PCI_HOST_GENERIC|SERIAL_OF_PLATFORM)=' "$SRC/ctrs.config" > "$config"
  cat "$SRC/ctrs-x86_64.config" >> "$config"
fi
make -s ARCH="$KARCH" LLVM=1 allnoconfig KCONFIG_ALLCONFIG="$config"
missing=0
wanted=$(grep -E '^CONFIG_[A-Z0-9_]+=y' "$config")
while IFS= read -r line; do
  grep -qx "$line" .config || { echo "MISSING: $line"; missing=1; }
done <<EOF
$wanted
EOF
[ "$missing" = 0 ] || { echo "some options were not applied (dependency not met)" >&2; exit 1; }
make -s -j"$(nproc)" ARCH="$KARCH" LLVM=1 "${built##*/}"
if [ "$KARCH" = x86_64 ]; then
  llvm-strip --strip-debug -o "/out/$image.partial" "$built"
else
  cp "$built" "/out/$image.partial"
fi
mv "/out/$image.partial" "/out/$image"
cp .config "/out/$kconfig"
ls -la "/out/$image"
