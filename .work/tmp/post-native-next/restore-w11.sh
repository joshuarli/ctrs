#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/macos-fixture-entrypoints"
receipt="$root/.work/native-perf/pyramid/20261122T161048Z/summary.json"
output="$root/.work/native-perf/inputs/w11-worker-v1"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1
expected_start="Sun Nov 22 08:10:46 2026"
printf 'Waiting for serial Mac queue PID 57342 (%s)\n' "$expected_start"
while [[ "$(ps -p 57342 -o lstart= | xargs)" == "$expected_start" ]]; do
    sleep 10
done
jaq -e '[.workloads[].name] == ["w2-api:cohort", "w14-idle-resume:cohort", "w6-build:memory6144"]' "$receipt"
perf-gate-ready -1
if [[ -e "$output/layout/oci-layout" ]]; then
    printf 'A W11 layout already exists at %s\n' "$output/layout"
    exit 0
fi
test "$(git -C "$lane" rev-parse HEAD:bench/native/fixtures/w11-v2/restore.py)" = "$(git -C "$lane" rev-parse 8b800f5:bench/native/fixtures/w11-v2/restore.py)"
test -z "$(git -C "$lane" status --porcelain -- bench/native/fixtures/w11-v2/restore.py)"
pin="$root/bench/native/fixtures/w11-v2/worker-pin.json"
scratch=$(mktemp -d "$root/.work/tmp/w11-export.XXXXXX")
for worker in "$(jaq -er .source_image_id "$pin")" "$(jaq -er .worker.config "$pin")"; do
    printf 'Trying pinned worker image %s\n' "$worker"
    archive="$scratch/${worker#sha256:}.tar"
    if docker -H "unix://$HOME/.orbstack/run/docker.sock" image save --platform linux/arm64 -o "$archive" "$worker"; then
        if python3 - "$lane" "$pin" "$archive" "$output" <<'PY'
import json
from pathlib import Path
import runpy
import sys

lane, pin, archive, output = map(Path, sys.argv[1:])
restore = runpy.run_path(str(lane / 'bench/native/fixtures/w11-v2/restore.py'))['restore']
print(restore(archive, output, json.loads(pin.read_text())['worker']))
PY
        then
            exit 0
        fi
    fi
done
printf 'OrbStack could not export a layout with the pinned worker blobs.\n' >&2
exit 1
