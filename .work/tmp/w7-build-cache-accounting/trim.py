import json
from pathlib import Path
import secrets
import shutil
import time

import diagnostic_signals
import resource_cells
import runner


diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / 'target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '634d3e78323239c69b058b5a0275f972f4e5c975464acf55a3c44b002eeb20f8'
run = 'w7-warm-trim-' + secrets.token_hex(3)
out = runner.RESULTS / run
out.mkdir(parents=True)
print(out, flush=True)
root = runner.WORK / 'engines/ctrs-warm'
engine = runner.Engine('ctrs', run, fresh_dir=root, resource_lane='installed-default')
disk = root / 'data/vm/data.img'
identity = disk.stat()
helper = (runner.BENCH / 'diagnostics/storage_trim_guest.py').read_text()
volume = run + '-sentinel'
label = 'dev.ctrs.campaign.run=' + run
name = 'buildx_buildkit_ctrs-build0'
expected_image = 'sha256:8429389a5051c2dd8247d6d78f82e8960e03e7e9935561d202c6f9cf05a0e016'
builder_format = '{{.Image}} {{index .Config.Labels "dev.ctrs.builder"}} {{.State.Running}}'
receipt = {}
created = False


def capture(stage):
    observation = resource_cells.allocation_snapshot([disk], include_private=True)
    assert observation['status'] == 'ok', observation
    record, = observation['files']
    assert (record['device'], record['inode']) == (identity.st_dev, identity.st_ino)
    receipt[stage] = {'file': observation, 'host_free_bytes': shutil.disk_usage(runner.REPO).free}
    (out / 'reclaim.json').write_text(json.dumps(receipt, indent=2) + '\n')
    return record


def builder_state():
    pin, owned, running = engine.sh(['container', 'inspect', '--format', builder_format, name]).stdout.split()
    assert pin == expected_image and owned == '1'
    return running


def observe_builder(stage):
    if builder_state() == 'false':
        engine.sh(['start', name], timeout=60)
    for _ in range(20):
        result = engine.sh(['exec', name, 'buildctl', 'du', '--format', '{{json .}}'], check=False, timeout=30)
        if result.returncode == 0:
            break
        time.sleep(.25)
    assert result.returncode == 0, result.stderr
    (out / (stage + '-buildctl.json')).write_text(result.stdout)
    return json.loads(result.stdout)


try:
    capture('stopped')
    engine.ensure_up()
    assert engine.dir == root and engine.proc is not None and engine.proc.poll() is None
    refs, images = runner.prepare_pinned_stack(engine, out / 'pinned-compose.json')
    receipt['pinned_images'] = images
    rows = observe_builder('before')
    policy = engine.sh(['exec', name, 'buildctl', 'debug', 'workers', '--verbose']).stdout
    (out / 'worker-policy.txt').write_text(policy)
    engine.sh(['stop', '--time', '15', name], timeout=45)
    assert builder_state() == 'false'
    engine.sh(['volume', 'create', '--label', label, volume])
    created = True

    def guest(action):
        result = engine.sh(['run', '--rm', '--privileged', '--network', 'none', '--pull=never',
                            '--label', label, '--mount', f'type=volume,src={volume},dst=/probe',
                            '--entrypoint', 'python3', refs['api'], '-c', helper, action], timeout=150)
        return json.loads(result.stdout)

    receipt['seed'] = guest('seed')
    capture('idle_start')
    time.sleep(5)
    capture('before_trim')
    receipt['trim'] = guest('trim')
    assert receipt['trim']['sentinel_sha256'] == receipt['seed']['sentinel_sha256']
    print('FITRIM complete', flush=True)
    capture('after_trim')
    time.sleep(5)
    capture('after_trim_quiet')
    engine.stop()
    capture('trimmed_stopped')
    engine.ensure_up()
    assert engine.proc is not None and engine.proc.poll() is None
    receipt['after_restart'] = guest('sample')
    assert receipt['seed']['sentinel_sha256'] == receipt['after_restart']['sentinel_sha256']
    _, post_images = runner.prepare_pinned_stack(engine, out / 'restarted-compose.json')
    assert images == post_images
    after_buildkit = observe_builder('after')
    assert sorted(rows, key=lambda row: row['id']) == sorted(after_buildkit, key=lambda row: row['id'])
    capture('verified')
    print(f'restart verified pinned images, sentinel and {len(rows)} identical BuildKit records', flush=True)
finally:
    try:
        if created and engine.proc is not None and engine.proc.poll() is None:
            owner = engine.sh(['volume', 'inspect', '--format',
                               '{{index .Labels "dev.ctrs.campaign.run"}}', volume]).stdout.strip()
            assert owner == run
            engine.sh(['volume', 'rm', volume])
    finally:
        engine.stop()
