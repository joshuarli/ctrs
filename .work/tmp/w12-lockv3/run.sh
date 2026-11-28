#!/bin/zsh
set -euo pipefail
fixture_context=$PWD/.work/tmp/w12-lockv3
fixture_tag="np-w12-kutt:v2"
fixture_socket="unix://$HOME/.orbstack/run/docker.sock"
export BUILDX_CONFIG="$fixture_context/buildx"
unset DOCKER_CONTEXT DOCKER_HOST BUILDX_BUILDER
build() {
    local rebuild=$1
    docker --host "$fixture_socket" buildx build --builder default --no-cache \
        --platform linux/arm64 --provenance=false --sbom=false --progress plain \
        --build-arg SOURCE_DATE_EPOCH=0 \
        --output "type=docker,dest=$fixture_context/$rebuild.tar,name=$fixture_tag,rewrite-timestamp=true" \
        "$fixture_context"
    tar -xOf "$fixture_context/$rebuild.tar" manifest.json |
        jaq -er '.[0].Config' > "$fixture_context/$rebuild.config-path"
    tar -xOf "$fixture_context/$rebuild.tar" "$(cat "$fixture_context/$rebuild.config-path")" \
        > "$fixture_context/$rebuild.config.json"
}
build first
docker --host "$fixture_socket" image load --input "$fixture_context/first.tar"
docker --host "$fixture_socket" run --rm --network none --platform linux/arm64 \
    --label dev.ctrs.campaign.run=w12-repro "$fixture_tag" sh -ec \
    'cp -a /fixture/source /app; cd /app; cp /fixture/install-lock.json package-lock.json; npm ci --offline --legacy-peer-deps --cache /fixture/npm-cache --no-audit --no-fund'
build second
cmp "$fixture_context/first.config.json" "$fixture_context/second.config.json"
