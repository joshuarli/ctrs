#!/bin/sh
# Puts the guest kernel and the empty data disk (data.img) in guest/out,
# from a local cache when what they're built from hasn't changed,
# otherwise by building them (cargo xtask kernel / disk, which need a docker
# engine) and caching the result.
#   scripts/ci/guest-cache.sh
set -eu
cache="${CTRS_CI_CACHE:-$HOME/Library/Caches/ctrs-ci}"
mkdir -p "$cache" guest/out

kernel_key=$(cat guest/kernel/build.sh guest/kernel/ctrs.config guest/kernel/patches/*.patch sources.lock.json 2>/dev/null | sha256sum | cut -c1-16)
if [ -f "$cache/Image-$kernel_key" ]; then
  echo "kernel: cached ($kernel_key)"
else
  echo "kernel: building ($kernel_key)"
  cargo xtask kernel
  cp guest/out/Image "$cache/Image-$kernel_key"
fi
cp "$cache/Image-$kernel_key" guest/out/Image

# The disk is a blank, sparse ext4 image; its recipe lives in xtask's disk().
disk_key=$(awk '/^fn disk\(/,/^}/' xtask/src/main.rs | sha256sum | cut -c1-16)
if [ -f "$cache/data-$disk_key.img" ]; then
  echo "disk: cached ($disk_key)"
else
  echo "disk: building ($disk_key)"
  cargo xtask disk
  cp -c guest/out/data.img "$cache/data-$disk_key.img" 2>/dev/null || cp guest/out/data.img "$cache/data-$disk_key.img"
fi
# An APFS clone: instant, and the sparse 1 TiB stays a few MB.
rm -f guest/out/data.img
cp -c "$cache/data-$disk_key.img" guest/out/data.img 2>/dev/null || cp "$cache/data-$disk_key.img" guest/out/data.img
