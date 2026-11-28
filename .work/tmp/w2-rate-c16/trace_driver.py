import json
from pathlib import Path
import secrets

import diagnostic_signals
import runner
from diagnostics import w2_wake_trace

diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / '.work/wt/mac-layer-release/target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'
binary = Path(__file__).resolve().parent / 'traced'
name = 'w2-trace-clock-' + secrets.token_hex(3)
directory = runner.RESULTS / name
directory.mkdir()
print(directory, flush=True)
events = ('timer/hrtimer_start', 'timer/hrtimer_expire_entry', 'sched/sched_waking', 'sched/sched_switch')
script = (w2_wake_trace.TRACE_SCRIPT.replace('EVENTS', ' '.join(events))
          .replace('INSTANCE', name).replace('BUFFER', '16384')
          .replace('sleep WINDOW', '/tmp/clock-trace'))

for tag in ('ctrs', 'orbstack'):
    engine = runner.Engine(tag, name, resource_lane='installed-default')
    container = name + '-' + tag
    try:
        engine.ensure_up()
        refs, pins = runner.prepare_pinned_stack(engine, directory / (tag + '-images.json'))
        engine.sh(['run', '-d', '--pull=never', '--network', 'none', '--privileged',
                   '--name', container, '--label', 'dev.ctrs.campaign.run=' + name,
                   '--entrypoint', 'python3', refs['api'], '-c', 'import time; time.sleep(120)'])
        engine.sh(['cp', str(binary), container + ':/tmp/clock-trace'])
        target = engine.sh(['exec', container, 'sha256sum', '/tmp/clock-trace']).stdout.split()[0]
        if target != runner.sha256_file(binary):
            raise ValueError('copied timer binary differs')
        outcome = engine.sh(['exec', container, 'sh', '-c', script], timeout=60, check=False)
        (directory / (tag + '.trace')).write_text(outcome.stdout)
        (directory / (tag + '.stderr')).write_text(outcome.stderr)
        print(tag, outcome.returncode, outcome.stdout.splitlines()[:2], outcome.stderr[:300], flush=True)
    finally:
        engine.sh(['rm', '-f', container], check=False, timeout=30)
        engine.stop()
