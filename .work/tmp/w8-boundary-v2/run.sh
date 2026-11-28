#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-w8-boundary-v2"
release="$root/.work/wt/mac-layer-release"
release_logs="$root/.work/tmp/mac-layer-release"
evidence="$root/.work/native-perf/results/w8-paired-1efa95ef1e7d/trials/002-orbstack-W8-warm/containers-before.jsonl"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER CTRS_SOCKET CTRS_CPUS CTRS_MEMORY_MIB
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
tail_start='Sun Nov 22 15:29:23 2026'
[[ "$(ps -p 14500 -o command= | xargs)" == 'zsh .work/tmp/mac-w12-build-receipts/run.sh' ]]
[[ "$(ps -p 14500 -o lstart= | xargs)" == "$tail_start" ]]
printf 'Waiting for the Mac queue before the corrected W8 comparison and controls.\n'
wait_for_process 14500 "$tail_start"
test "$(git -C "$lane" rev-parse HEAD)" = 1e4fa491d6b66d5437084a73583f9a4f08368e34
test -z "$(git -C "$lane" status --porcelain)"
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$release/target/release/ctrs"
for content in retained derived; do
    result_dir=$(awk '/^results: / {sub(/^results: /, ""); print}' "$release_logs/$content.log")
    jaq -e '.correctness == true and .errors == []' "$result_dir/result.json"
done
scratch=$(awk '/^Isolated runtime store: / {sub(/^Isolated runtime store: /, ""); print}' "$release_logs/run.log")
test -d "$scratch/engines/ctrs-warm"
registry=$(jaq -er 'select(.Names == "npw8-reg-orbstack" and .Image == "registry:2") | .ID' "$evidence")
port=$(jaq -er '.orbstack.port' "$root/.work/native-perf/registry-state.json")
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
exec python3 - "$root" "$release" "$scratch" "$registry" "$port" <<'PY'
import json
from pathlib import Path
import re
import sys
from types import SimpleNamespace

import diagnostic_signals
import runner
import w8_benchmark

root, release, scratch = map(Path, sys.argv[1:4])
registry_id, port = sys.argv[4:]
if not re.fullmatch(r'[a-f0-9]{64}', registry_id) or not port.isdecimal() or not 1 <= int(port) <= 65535:
    raise SystemExit('invalid archived registry identity or port')

runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
runner.DOCKER = runner.find_docker()
diagnostic_signals.install_cleanup_signals()
orb = runner.Engine('orbstack', 'w8-matched-resident-cohorts', resource_lane='installed-default')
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
    raise SystemExit('unexpected running containers on OrbStack before the W8 cohorts')
def clean_gate(directory, boundary):
    active = orb.sh(['ps', '--quiet', '--no-trunc'], timeout=30).stdout.split()
    (directory / f'{boundary}-orbstack-inventory.json').write_text(json.dumps(active) + "\n")
    return w8_benchmark.gate(directory, boundary) and not active

failed = 0
try:
    if running:
        print('Temporarily stopping the verified legacy W8 OrbStack registry:', registry_id)
        orb.sh(['stop', registry_id], timeout=45)
        if inspect_registry():
            raise RuntimeError('legacy OrbStack registry did not stop')
    modes = [('installed-default', 'retained', True)]
    modes.extend(('matched', content, load) for content in ('retained', 'derived') for load in (False, True))
    for lane, content, under_load in modes:
        print('W8 corrected cohort:', lane, content, 'under_load=', under_load, flush=True)
        result = w8_benchmark.run_batch(SimpleNamespace(
            layout=root / '.work/native-perf/inputs/w8-portfolio-v6/layout',
            resource_lane=lane, content=content,
            pairs=10, seed=1, under_load=under_load, diagnostic=False,
        ), gate_fn=clean_gate)
        failed |= int(bool(result))
finally:
    if running and not inspect_registry():
        orb.sh(['start', registry_id], timeout=45)
        if not inspect_registry():
            raise RuntimeError('legacy OrbStack registry did not resume')
        print('Restored the verified legacy W8 OrbStack registry:', registry_id)
raise SystemExit(failed)
PY
