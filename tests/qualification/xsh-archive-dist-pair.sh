#!/bin/sh
set -eu
cd "$(dirname "$0")"
root=$PWD
daemon=unix:///run/ctrs/docker.sock
builder_id=$(docker -H "$daemon" image inspect fnd2-ctrs-dist-builder:4e106d04 --format '{{.Id}}')
mkdir -p "$root/kache-cache" "$root/kache-runtime"
for side in base candidate; do
    case "$side" in base) revision=4e106d04;; candidate) revision=ae9bfd0b;; esac
    mkdir -p "$root/$side-target" "$root/artifacts/$side"
    docker -H "$daemon" run --rm --network none --cpus 1 --memory 4g --memory-swap 4g --name "fnd2-dist-$side"       -v "$root/$side:/src:ro" -v "$root/$side-target:/target" -v "$root/cache:/input-cache" -v "$HOME/.cargo/registry:/registry:ro"       -v "$HOME/.cargo/bin/kache:/tools/kache:ro" -v "$HOME/.cargo/bin/kache-engine:/tools/kache-engine:ro"       -v "$root/kache-cache:/kache-cache" -v "$root/kache-runtime:/kache-runtime" -v "$root/artifacts/$side:/artifacts"       -e CARGO_HOME=/input-cache -e CARGO_TARGET_DIR=/target -e CARGO_BUILD_JOBS=1 -e CARGO_INCREMENTAL=0       -e RUSTC_WRAPPER=/tools/kache -e KACHE_LOCAL_ONLY=1 -e KACHE_CACHE_DIR=/kache-cache -e KACHE_RUNTIME_DIR=/kache-runtime       -e CTRS_GIT_COMMIT="$revision" -w /src "$builder_id" /bin/sh -ec '
        rustc -Vv
        cargo -V
        nice -n 19 cargo build --locked --offline --profile dist -p ctrs -p ctrs-init
        for binary in ctrs ctrs-init; do
            src=/target/dist/$binary
            readelf -l "$src" > "/artifacts/$binary.program-headers"
            readelf -d "$src" > "/artifacts/$binary.dynamic"
            if grep -Eq "INTERP" "/artifacts/$binary.program-headers" || grep -Eq "NEEDED" "/artifacts/$binary.dynamic"; then exit 1; fi
            cp "$src" "/artifacts/$binary"
            wc -c "$src"
            sha256sum "$src"
        done
      ' > "$root/$side.log" 2>&1 || { tail -30 "$root/$side.log"; exit 1; }
done
