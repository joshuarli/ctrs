#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w8-allocation-metadata"
release="$root/.work/wt/mac-layer-release"
release_logs="$root/.work/tmp/mac-layer-release"
evidence="$root/.work/native-perf/results/w8-paired-1efa95ef1e7d/trials/002-orbstack-W8-warm/containers-before.jsonl"
worker_receipt="$root/.work/native-perf/results/w11-mixed-20261122T091336-64f6/orbstack/resource-plan.json"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for W14 before collecting W8 allocation and APFS private bytes.\n'
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 86892 "Sun Nov 22 10:15:47 2026"
wait_for_process 89109 "Sun Nov 22 10:18:56 2026"
test "$(git -C "$lane" rev-parse HEAD)" = aba1516ba9f9670c779859261402e61241a2da19
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$release_logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
scratch=$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$release_logs/run.log")
test -d "$scratch/engines/ctrs-warm"
registry=$(jaq -er 'select(.Names == "npw8-reg-orbstack" and .Image == "registry:2") | .ID' "$evidence")
port=$(jaq -er '.orbstack.port' "$root/.work/native-perf/registry-state.json")
jaq -e '.owned_files | length == 2 and all(type == "string")' "$worker_receipt"
backings=("${(@f)$(jaq -r '.owned_files[]' "$worker_receipt")}")
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
exec python3 - "$root" "$release" "$scratch" "$registry" "$port" "${backings[@]}" <<'PY'
import json
from pathlib import Path
import re
import sys
from types import SimpleNamespace

import diagnostic_signals
import runner
import w8_benchmark

root, release, scratch = map(Path, sys.argv[1:4])
registry_id, port, *paths = sys.argv[4:]
if not re.fullmatch(r'[a-f0-9]{64}', registry_id) or not port.isdecimal() or not 1 <= int(port) <= 65535:
    raise SystemExit('invalid archived registry identity or port')

runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
runner.DOCKER = runner.find_docker()
diagnostic_signals.install_cleanup_signals()
orb = runner.Engine('orbstack', 'w8-storage-retry', resource_lane='installed-default')
registry_name = runner.registry_name(orb.name)
registry_volume = runner.registry_volume(orb.name)

def inspect_registry():
    record, = json.loads(orb.sh(['inspect', '--type', 'container', registry_id], timeout=30).stdout)
    host = record['HostConfig']
    mounts = [(mount.get('Type'), mount.get('Name'), mount.get('Destination')) for mount in record['Mounts']]
    if (record['Id'] != registry_id or record['Name'] != '/' + registry_name
            or record['Config']['Image'] != runner.REGISTRY_IMAGE
            or host['RestartPolicy']['Name'] != 'unless-stopped'
            or host['PortBindings'] != {'5000/tcp': [{'HostIp': '127.0.0.1', 'HostPort': port}]}
            or mounts != [('volume', registry_volume, '/var/lib/registry')]):
        raise ValueError('OrbStack container no longer matches the archived campaign registry')
    return record['State']['Running']

orb.ensure_up()
running = inspect_registry()
running_ids = orb.sh(['ps', '--quiet', '--no-trunc'], timeout=30).stdout.split()
if running_ids != ([registry_id] if running else []):
    raise SystemExit('unexpected running containers on OrbStack before W8 allocation retry')
failed = 0
try:
    if running:
        print('Temporarily stopping the verified legacy W8 OrbStack registry:', registry_id)
        orb.sh(['stop', registry_id], timeout=45)
        if inspect_registry():
            raise RuntimeError('legacy OrbStack registry did not stop')
    for under_load in (False, True):
        for content in ('retained', 'derived'):
            print('W8 allocation retry:', content, 'under_load=', under_load, flush=True)
            result = w8_benchmark.run_batch(SimpleNamespace(
                layout=root / '.work/native-perf/inputs/w8-portfolio-v6/layout',
                resource_lane='installed-default', content=content,
                pairs=1, seed=1, under_load=under_load, diagnostic=True,
                orbstack_storage_file=[Path(path) for path in paths],
            ))
            failed |= int(bool(result))
finally:
    if running and not inspect_registry():
        orb.sh(['start', registry_id], timeout=45)
        if not inspect_registry():
            raise RuntimeError('legacy OrbStack registry did not resume')
        print('Restored the verified legacy W8 OrbStack registry:', registry_id)
raise SystemExit(failed)
PY
