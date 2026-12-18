#!/bin/sh
# Builds ctrs's guest kernel: allnoconfig + ctrs.config, no modules.
# The arm64 Image for Apple silicon. KPAGES=16k: the opt-in 16 KiB base-page kernel, from
# ctrs.config with its 4 KiB page line replaced by ctrs-16k.config.
# Run it through `cargo xtask kernel`: the host fetches the kernel tarball that
# sources.lock.json pins, checks its size and SHA-256, mounts it at /inputs and
# passes its version in KVER, so the lock is the only record of either.
set -eu
KVER="${KVER:?KVER is the pinned kernel version; run this through cargo xtask kernel}"
KPAGES="${KPAGES:-4k}"
case "$KPAGES" in
  4k) image=Image kconfig=.config ;;
  16k) image=Image-16k kconfig=.config-16k ;;
  *) echo "KPAGES must be 4k or 16k" >&2; exit 1 ;;
esac
apk add --no-cache bc bison diffutils elfutils-dev findutils flex gawk linux-headers lz4 make pahole patch perl xz >/dev/null
cd /build
[ -f "linux-$KVER/Makefile" ] && [ -f "linux-$KVER/scripts/Kbuild.include" ] || { rm -rf "linux-$KVER"; tar xJf "/inputs/linux-$KVER.tar.xz"; }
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
if [ "$KPAGES" = 16k ]; then
  config=/tmp/ctrs-16k.all.config
  grep -vx 'CONFIG_ARM64_4K_PAGES=y' /src/ctrs.config > "$config"
  cat /src/ctrs-16k.config >> "$config"
fi
make -s ARCH=arm64 LLVM=1 allnoconfig KCONFIG_ALLCONFIG="$config"
missing=0
wanted=$(grep -E '^CONFIG_[A-Z0-9_]+=y' "$config")
while IFS= read -r line; do
  grep -qx "$line" .config || { echo "MISSING: $line"; missing=1; }
done <<EOF
$wanted
EOF
[ "$missing" = 0 ] || { echo "some options were not applied (dependency not met)" >&2; exit 1; }
make -s -j"$(nproc)" ARCH=arm64 LLVM=1 Image
cp arch/arm64/boot/Image "/out/$image"
cp .config "/out/$kconfig"
ls -la "/out/$image"
