#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-httpie-freeze"
logs="$root/.work/tmp/mac-httpie-freeze"
historical="$root/.work/native-perf/results/base-20261122T065539-5b0c/trials/019-orbstack-W7-warm"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_DEFAULT_PLATFORM BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the native comparison and combined runtime queue.\n'
wait_for_process 94343 "Sun Nov 22 10:29:38 2026"
wait_for_process 95824 "Sun Nov 22 10:32:29 2026"
test "$(git -C "$lane" rev-parse HEAD)" = 7d8a7d8c5bb17198002b2fe6e932a997a902e759
test -z "$(git -C "$lane" status --porcelain)"
test "$(uname -m)" = arm64
test -S "$HOME/.orbstack/run/docker.sock"
test ! -e "$logs/httpie-arm64.tar"
test ! -e "$logs/freeze.json"
export DOCKER_HOST="unix://$HOME/.orbstack/run/docker.sock" BUILDX_CONFIG="$logs/buildx"
docker version --format '{{json .Server}}' > "$logs/orbstack-server.json"
jaq -e '.Os == "linux" and .Arch == "arm64" and (.KernelVersion | test("-orbstack-"))' "$logs/orbstack-server.json"
ctx=$(mktemp -d "$logs/ctx.XXXXXX")
mkdir "$ctx/stamp"
cp "$lane/bench/native/fixtures/w7/httpie/Dockerfile" "$ctx/Dockerfile"
cmp "$ctx/Dockerfile" "$historical/ctx-httpie/Dockerfile"
cp "$historical/ctx-httpie/httpie-3.2.4.tar.gz" "$ctx/"
printf '%s  %s\n' '302ad436c3dc14fd0d1b19d4572ef8d62b146bcd94b505f3c2521f701e2e7a2a' "$ctx/httpie-3.2.4.tar.gz" | shasum -a 256 -c
jaq -jer 'select(.note.exit == 0) | .note.stdout' "$historical/httpie_incr-probe.json" > "$ctx/stamp/note.txt"
cmp "$ctx/stamp/note.txt" "$historical/ctx-httpie/stamp/note.txt"
shasum -a 256 "$ctx"/{Dockerfile,httpie-3.2.4.tar.gz,stamp/note.txt} > "$logs/context.sha256"
id=$(uuidgen | tr '[:upper:]' '[:lower:]')
tag="np-httpie-first-use:$id"
docker buildx build --load --builder default --platform linux/arm64 --provenance=false \
    --progress=rawjson --metadata-file "$logs/build-metadata.json" \
    --label "dev.ctrs.campaign.run=$id" --tag "$tag" "$ctx" > "$logs/build.log" 2>&1
docker image inspect --format '{{json .}}' "$tag" > "$logs/orbstack-image.json"
jaq -e --arg id "$id" '.Config.Labels["dev.ctrs.campaign.run"] == $id' "$logs/orbstack-image.json"
docker image save --platform linux/arm64 --output "$logs/httpie-arm64.tar" "$tag"
export PYTHONPATH="$lane/bench/native"
python3 - "$logs" "$ctx" "$tag" <<'PY' > "$logs/freeze.json.pending"
import json
from pathlib import Path
import sys
import httpie_first_use

logs, context = map(Path, sys.argv[1:3])
identity = httpie_first_use.archive_identity(logs / 'httpie-arm64.tar')
image = json.loads((logs / 'orbstack-image.json').read_text())
image_id = httpie_first_use.verify_loaded_image(image, identity)
print(json.dumps({**identity, 'reference': sys.argv[3], 'orbstack_image_id': image_id,
                  'expected_note': (context / 'stamp/note.txt').read_text(),
                  'source_build': 'new single image build from the pinned W7 context'}, indent=2))
PY
mv "$logs/freeze.json.pending" "$logs/freeze.json"
cat "$logs/freeze.json"
