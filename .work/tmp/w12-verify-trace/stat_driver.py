from contextlib import contextmanager
import json
from pathlib import Path
import secrets
import shutil

import diagnostic_signals
import runner
import workspace
from diagnostics import w2_wake_trace

diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / '.work/wt/mac-layer-release/target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'
name = 'w12-stat-mask-' + secrets.token_hex(3)
directory = runner.RESULTS / name
directory.mkdir(exist_ok=True)
print(directory, flush=True)

start = r'''set -eu
T=/sys/kernel/tracing
[ -d "$T/events" ] || mount -t tracefs nodev "$T"
trace="$T/instances/INSTANCE"
mkdir "$trace"
cd "$trace"
echo 0 > tracing_on
echo mono > trace_clock
echo 32768 > buffer_size_kb
for e in EVENTS; do echo 1 > "events/$e/enable"; done
echo 1 > tracing_on
'''
finish = '''set -eu
T=/sys/kernel/tracing
instance="$T/instances/INSTANCE"
cd "$instance"
echo 0 > tracing_on
''' + w2_wake_trace.TRACE_SCRIPT.split("echo 0 > tracing_on\nawk ", 1)[1].join(('awk ', '')) + '''
cd "$T"
rmdir "$instance"
'''


binary = Path(__file__).resolve().parent / 'statmask'
scratch = binary.parent / name
scratch.mkdir()
work = scratch / 'bind'
work.mkdir()
for sample in range(4):
    for group in range(8):
        directory_input = work / str(sample) / str(group)
        directory_input.mkdir(parents=True)
        for index in range(256):
            (directory_input / f'file-{index:04d}').write_bytes(b'x' * (index % 128 + 1))
engine = runner.Engine('ctrs', name, resource_lane='installed-default')
events = 'fuse/fuse_request_send fuse/fuse_request_end'
try:
    engine.ensure_up()
    refs, _ = runner.prepare_pinned_stack(engine, directory / 'images.json')
    engine.sh(['run', '-d', '--network', 'none', '--privileged',
               '--pull=never', '--name', name, '--label',
               'dev.ctrs.campaign.run=' + name, '--mount',
               f'type=bind,src={work},dst=/fixture-stat,readonly',
               '--entrypoint', 'python3', refs['api'], '-c', 'import time; time.sleep(150)'])
    engine.sh(['cp', str(binary), name + ':/tmp/fs-stat-mask'])
    actual = engine.sh(['exec', name, 'sha256sum', '/tmp/fs-stat-mask']).stdout.split()[0]
    if actual != runner.sha256_file(binary):
        raise ValueError('statx probe differs from built binary')
    for sample, mode in enumerate(('basic', 'btime', 'btime', 'basic')):
        trace = f'{name}-{sample}'
        begin = start.replace('INSTANCE', trace).replace('EVENTS', events)
        end = finish.replace('INSTANCE', trace)
        engine.sh(['exec', name, 'sh', '-c', begin])
        try:
            raw = engine.sh(['exec', name, '/tmp/fs-stat-mask', mode, '/fixture-stat/' + str(sample)]).stdout
            report = json.loads(raw)
        finally:
            outcome = engine.sh(['exec', name, 'sh', '-c', end], timeout=45, check=False)
            (directory / f'{sample}-{mode}.trace').write_text(outcome.stdout)
            if outcome.returncode != 0 or not outcome.stdout.startswith('LOST 0\n'):
                raise ValueError(f'invalid statx trace: {outcome.returncode} {outcome.stderr[:200]}')
        if report['files'] != 2048 or report['bytes'] != 132096:
            raise ValueError(f'wrong file count for statx mask: {report}')
        record = {'sample': sample, 'mask': mode, 'binary_sha256': actual, **report}
        print(json.dumps(record), flush=True)
        with (directory / 'checks.jsonl').open('a') as out:
            print(json.dumps(record), file=out)
finally:
    engine.sh(['rm', '-f', name], check=False, timeout=30)
    engine.stop()
