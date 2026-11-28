#!/bin/zsh
set -euo pipefail
root=$PWD
growth=.work/native-perf/results/w11-mixed-20261122T121618-26c7
lane="$root/.work/wt/w11-trim"
release="$root/.work/wt/mac-layer-release"
logs="$root/.work/tmp/w11-trim"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset CTRS_CPUS CTRS_MEMORY_MIB DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
parent=49899
child=49981
started="Sun Nov 22 12:07:52 2026"
test "$(ps -p "$parent" -o lstart= | xargs)" = "$started"
test "$(ps -p "$parent" -o command= | xargs)" = "zsh .work/tmp/w11-growth-proof/run-private.sh"
test "$(ps -p "$child" -o lstart= | xargs)" = "$started"
test "$(ps -p "$child" -o ppid= | xargs)" = "$parent"
if [[ "$(ps -p "$child" -o state= | xargs)" != Z* ]]; then
    test "$(ps -p "$child" -o command= | xargs)" = "zsh .work/tmp/w11-growth-proof/private-after-w12.sh"
fi
test "$(ps -p 84287 -o lstart= | xargs)" = "Sun Nov 22 10:11:26 2026"
[[ "$(ps -p 84287 -o state= | xargs)" == T* ]]
kill -STOP "$parent"
resume_parent() {
    if [[ "$(ps -p "$parent" -o lstart= | xargs)" == "$started" ]]; then
        kill -CONT "$parent"
    fi
}
trap resume_parent EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
[[ "$(ps -p "$parent" -o state= | xargs)" == T* ]]
printf 'Waiting for the OrbStack W11 leg before cloning the completed ctrs disk.\n'
while [[ "$(ps -p "$child" -o lstart= | xargs)" == "$started" &&
          "$(ps -p "$child" -o state= | xargs)" != Z* ]]; do
    sleep 5
done
test "$(git -C "$lane" rev-parse HEAD)" = "$(cat "$logs/source.sha")"
test -z "$(git -C "$lane" status --porcelain)"
printf '%s  %s\n' \
    a2df9e0330b4296060cf02e10cc1fcca1dcaea03a602fd9243d3570282ed6676 "$growth/trials.jsonl" \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
codesign --verify --strict "$release/target/release/ctrs"
jaq -e '.status == "passed" and .cleanup_errors == []' "$growth/driver-result.json"
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
scratch=$(mktemp -d "$TMPDIR/w11trim.XXXXXX")
python3 - "$root" "$lane" "$release" "$growth" "$scratch" "$logs" <<'PY'
import json
from pathlib import Path
import subprocess
import sys
import time

from diagnostics.w8_under_pull import require_baseline_images
import resource_cells
import runner

root, lane, release, growth, scratch, logs = map(Path, sys.argv[1:])
plan = json.loads((growth / 'ctrs/resource-plan.json').read_text())
original, = map(Path, plan['owned_files'])
expected = (root / '.work/tmp/w11g.o1M8Gm/ctrs/data/vm/data.img').resolve(strict=True)
if original.resolve(strict=True) != expected or original.is_symlink():
    raise ValueError('unexpected W11 backing file identity')
record, = [json.loads(line) for line in (growth / 'trials.jsonl').read_text().splitlines()]
file, = record['resources']['cycle_growth']['observations'][-1]['allocation']['files']
st = original.stat()
if (st.st_dev, st.st_ino) != (file['device'], file['inode']):
    raise ValueError('completed W11 backing identity changed')
holders = subprocess.run(['lsof', '-t', '--', str(original)], capture_output=True, text=True)
if holders.stdout or holders.returncode != 1 or holders.stderr:
    raise ValueError('W11 source is still held open or its ownership cannot be confirmed')
clone = scratch / 'clone'
clone.mkdir()
subprocess.run(['cp', '-cR', str(original.parents[1]), str(clone / 'data')], check=True)
disk = clone / 'data/vm/data.img'
if disk.stat().st_ino == st.st_ino or disk.stat().st_size != st.st_size:
    raise ValueError('unexpected APFS clone identity or length')
runner.WORK = scratch
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = release / 'target/release/ctrs'
helper = (lane / 'bench/native/diagnostics/storage_trim_guest.py').read_text()
contract = json.loads((runner.FIXTURES / 'w8-v6/portfolio.json').read_text())
pin = contract['images']['np-v6/api']
image = pin['config']
run = f'w11trim-{scratch.name.rsplit(".", 1)[-1]}'
volume = run + '-volume'
engine = runner.Engine('ctrs', run, fresh_dir=clone, resource_lane='installed-default')
results = {'source': str(original), 'clone': str(disk), 'guest': {}, 'host': {}}
summary = logs / 'trim-receipt.json'
created = False

def host(stage):
    receipt = resource_cells.allocation_snapshot([disk, original], include_private=True)
    if receipt['status'] != 'ok':
        raise ValueError(receipt['errors'])
    results['host'][stage] = receipt

def check_image():
    observed = json.loads(engine.sh(['image', 'inspect', image]).stdout)
    require_baseline_images('ctrs', {'api': pin}, observed)

def guest(operation):
    result = engine.sh(['run', '--rm', '--privileged', '--network', 'none', '--pull=never',
        '--label', f'dev.ctrs.campaign.run={run}', '--mount', f'type=volume,src={volume},dst=/probe',
        '--entrypoint', 'python3', image, '-c', helper, operation], timeout=300)
    row = json.loads(result.stdout)
    results['guest'][operation if operation != 'sample' else f'sample-{len(results["guest"])}'] = row
    return row

try:
    host('cloned_stopped')
    engine.ensure_up()
    if engine.proc is None or engine.proc.poll() is not None:
        raise ValueError('trim requires a daemon launched for the cloned disk')
    check_image()
    engine.sh(['volume', 'create', '--label', f'dev.ctrs.campaign.run={run}', volume])
    created = True
    seeded = guest('seed')
    host('before_idle')
    time.sleep(10)
    host('before_trim')
    trimmed = guest('trim')
    if seeded['sentinel_sha256'] != trimmed['sentinel_sha256']:
        raise ValueError('probe file changed before or during discard')
    time.sleep(10)
    host('after_trim')
    engine.stop()
    engine.ensure_up()
    check_image()
    if guest('sample')['sentinel_sha256'] != seeded['sentinel_sha256']:
        raise ValueError('probe file changed across discard and restart')
    results['sentinel_and_image_verified'] = True
finally:
    try:
        if created and engine.proc is not None and engine.proc.poll() is None:
            info, = json.loads(engine.sh(['volume', 'inspect', volume]).stdout)
            if info['Name'] != volume or info['Labels'].get('dev.ctrs.campaign.run') != run:
                raise ValueError('trim probe volume ownership changed')
            engine.sh(['volume', 'rm', volume])
    finally:
        engine.stop()
        summary.write_text(json.dumps(results, indent=2) + '\n')
print(f'trim receipt: {summary}')
PY
