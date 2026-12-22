#!/bin/sh
# Builds the complete corresponding source archive for the guest kernel.
set -eu
out=${1:?"usage: scripts/ci/kernel-source.sh <output.tar.xz>"}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
case $out in
  /* | [A-Za-z]:*) ;;
  *) out=$PWD/$out ;;
esac
# The version and tarball come from sources.lock.json; the fetch checks the tarball's size and SHA-256.
fetched=$(sh bootstrap/buildlib-tasks scripts/fetch-input.xsh linux)
kver=${fetched%% *}
tarball=${fetched#* }
[ -f "$tarball" ] || { echo "scripts/fetch-input.xsh printed \"$fetched\", not VERSION PATH" >&2; exit 1; }
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tar -xJf "$tarball" -C "$tmp"
cd "$tmp/linux-$kver"
for patch in "$root"/guest/kernel/patches/*.patch; do
  patch -p1 -s < "$patch"
done
mkdir ctrs
cp "$root/guest/kernel/build.sh" "$root/guest/kernel/ctrs.config" ctrs/
cp -R "$root/guest/kernel/patches" ctrs/
printf '%s\n' \
  "ctrs guest kernel corresponding source" \
  "Upstream: https://cdn.kernel.org/pub/linux/kernel/v${kver%%.*}.x/linux-$kver.tar.xz (pinned in sources.lock.json)" \
  "All patches in ctrs/patches have already been applied to this tree." \
  "Build with ctrs/build.sh as described in the ctrs repository." > ctrs/SOURCE
mkdir -p "$(dirname "$out")"
XZ_OPT=${XZ_OPT:--T0} tar -cJf "$out" -C "$tmp" "linux-$kver"
