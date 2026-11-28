import json
from pathlib import Path
import secrets

import diagnostic_signals
import runner

diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / '.work/wt/mac-layer-release/target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'
root = Path(__file__).resolve().parent
binary = root / 'clock'
binary_hash = runner.sha256_file(binary)
name = 'w2-clock-periodic-' + secrets.token_hex(3)
directory = runner.RESULTS / name
directory.mkdir()
print(directory, flush=True)
with (directory / 'checks.jsonl').open('x') as out:
    for index, (tag, mode) in enumerate((
        ('ctrs', 'sleep'), ('ctrs', 'periodic'), ('orbstack', 'sleep'), ('orbstack', 'periodic'),
        ('orbstack', 'periodic'), ('orbstack', 'sleep'), ('ctrs', 'periodic'), ('ctrs', 'sleep'),
    )):
        engine = runner.Engine(tag, name, resource_lane='installed-default')
        container = name + '-' + str(index)
        try:
            engine.ensure_up()
            refs, pins = runner.prepare_pinned_stack(engine, directory / (tag + '-images.json'))
            engine.sh(['run', '-d', '--pull=never', '--network', 'none',
                       '--name', container, '--label', 'dev.ctrs.campaign.run=' + name,
                       '--entrypoint', 'python3', refs['api'], '-c', 'import time; time.sleep(120)'])
            engine.sh(['cp', str(binary), container + ':/tmp/wake-check'])
            actual = engine.sh(['exec', container, 'sha256sum', '/tmp/wake-check']).stdout.split()[0]
            if actual != binary_hash:
                raise ValueError('copied timer binary differs')
            receipt = json.loads(engine.sh(['exec', container, '/tmp/wake-check', mode], timeout=35).stdout)
            assert receipt['samples'] == 10_000 and receipt['timer_slack_ns'] == [50_000] and receipt['waiters'] == 1 and receipt['mode'] == mode
            row = {'engine': tag, 'pair_id': 1 + index // 4,
                   'native_binary_sha256': binary_hash, **receipt}
            print(json.dumps(row), file=out, flush=True)
            print(json.dumps(row), flush=True)
        finally:
            engine.sh(['rm', '-f', container], check=False, timeout=30)
            engine.stop()
