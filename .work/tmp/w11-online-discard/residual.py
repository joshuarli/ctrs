import json
import os
from pathlib import Path
import subprocess
import sys
import time

from diagnostics.w8_under_pull import require_baseline_images
import resource_cells
import runner

lane, release, growth, scratch, logs = map(Path, sys.argv[1:])
plan = json.loads((growth / 'ctrs/resource-plan.json').read_text())
original, = map(Path, plan['owned_files'])
private = Path(os.environ['W11_PRIVATE_ROOT']).resolve(strict=True)
expected = (private / 'data/vm/data.img').resolve(strict=True)
if original.resolve(strict=True) != expected or original.is_symlink():
    raise ValueError('unexpected W11 backing file identity')
record, = [json.loads(line) for line in (growth / 'trials.jsonl').read_text().splitlines()]
file, = record['resources']['cycle_growth']['observations'][-1]['allocation']['files']
if record['engine'] != 'ctrs' or record['correctness']['ok'] is not True:
    raise ValueError('expected a successful ctrs mixed-workload receipt')
if record['resources']['cycle_growth']['minimum_coverage_met'] is not True:
    raise ValueError('fresh growth diagnostic did not observe enough full cycles')
st = original.stat()
if (st.st_dev, st.st_ino) != (file['device'], file['inode']):
    raise ValueError('completed W11 backing identity changed')
holders = subprocess.run(['lsof', '-t', '--', str(original)], capture_output=True, text=True)
if holders.stdout or holders.returncode != 1 or holders.stderr:
    raise ValueError('W11 source is still held open or its ownership cannot be confirmed')
disk = original
runner.WORK = scratch
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = release / 'target/release/ctrs'
helper = (lane / 'bench/native/diagnostics/storage_trim_guest.py').read_text()
contract = json.loads((runner.FIXTURES / 'w8-v6/portfolio.json').read_text())
pin = contract['images']['np-v6/api']
image = pin['config']
run = 'w11-online-residual-' + private.name
volume = run + '-volume'
engine = runner.Engine('ctrs', run, fresh_dir=private)
results = {'source': str(disk), 'w11_growth_run': str(growth), 'guest': {}, 'host': {}}
summary = logs / f'residual-{private.name}.json'
created = False

def host(stage):
    receipt = resource_cells.allocation_snapshot([disk], include_private=True)
    if receipt['status'] != 'ok' or receipt['exclusive_allocation_status'] != 'ok':
        raise ValueError((receipt['errors'], receipt['exclusive_allocation_errors']))
    found, = receipt['files']
    if (found['device'], found['inode']) != (st.st_dev, st.st_ino):
        raise ValueError('owned backing identity changed during trim')
    results['host'][stage] = receipt
    if stage in ('fresh_stopped', 'before_trim', 'after_trim') and (
            found['allocated_bytes'] != found['exclusive_allocated_bytes']):
        raise ValueError(f'owned backing file has shared extents at {stage}')


def verify_boot():
    import ownership
    identity = ownership.discover(engine.name, Path(engine.socket.removeprefix("unix://")), engine.dir)
    required = identity["required_processes"]
    paths = [Path(os.environ["CTRS_GUEST_DIR"]) / name for name in ("Image", "initramfs.cpio")]
    assert {a["sha256"] for p in required if p["role"] == "vm" for a in p["boot_assets"]} == {
        runner.sha256_file(path) for path in paths
    }
    assert [p["executable"]["sha256"] for p in required if p["role"] == "daemon"] == [runner.sha256_file(runner.CTRS_BIN)]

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
    host('fresh_stopped')
    engine.ensure_up()
    if engine.proc is None or engine.proc.poll() is not None:
        raise ValueError('trim requires a daemon launched for the fresh disk')
    check_image()
    engine.sh(['volume', 'create', '--label', f'dev.ctrs.campaign.run={run}', volume])
    created = True
    seeded = guest('seed')
    verify_boot()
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
    sampled = guest('sample')
    verify_boot()
    if sampled['sentinel_sha256'] != seeded['sentinel_sha256']:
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
