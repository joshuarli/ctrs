from contextlib import contextmanager
import json
from pathlib import Path
import secrets
import shutil

import diagnostic_signals
import runner
from diagnostics import w2_wake_trace

diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / '.work/wt/mac-layer-release/target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'
name = 'w12-install-no-notify-' + secrets.token_hex(3)
ctx = runner.RunContext(name)
ctx.resource_lane = 'installed-default'
ctx.design = 'offline-install-fuse-attribution'
directory = ctx.results_dir
directory.mkdir(exist_ok=True)
print(directory, flush=True)
phase = runner.resource_phase

start = r'''set -eu
T=/sys/kernel/tracing
[ -d "$T/events" ] || mount -t tracefs nodev "$T"
trace="$T/instances/INSTANCE"
mkdir "$trace"
cd "$trace"
echo 0 > tracing_on
echo mono > trace_clock
echo 65536 > buffer_size_kb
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


@contextmanager
def traced(engine, rec, section):
    if section != 'install':
        with phase(engine, rec, section):
            yield
        return
    if engine.name != 'ctrs' or engine.proc is None or engine.proc.poll() is not None:
        raise ValueError('notification loss diagnostic requires an owned ctrs daemon')
    layout = rec['metrics']['layout']
    trace = name + ('-bind' if layout == 'full-bind' else '-mixed')
    helper = trace + '-helper'
    refs, _ = runner.prepare_pinned_stack(engine, directory / (layout + '-images.json'))
    engine.sh(['run', '-d', '--network', 'none', '--privileged',
               '--pull=never', '--name', helper, '--label',
               'dev.ctrs.campaign.run=' + name, '--entrypoint', 'python3',
               refs['api'], '-c', 'import time; time.sleep(180)'])
    result = directory / (layout + '.trace')
    events = 'fuse/fuse_request_send fuse/fuse_request_end'
    try:
        engine.sh(['exec', helper, 'sh', '-c', start.replace('INSTANCE', trace).replace('EVENTS', events)])
        with phase(engine, rec, section):
            yield
    finally:
        try:
            outcome = engine.sh(['exec', helper, 'sh', '-c', finish.replace('INSTANCE', trace)],
                                timeout=120, check=False)
            result.write_text(outcome.stdout)
            if outcome.returncode != 0 or not outcome.stdout.startswith('LOST 0\n'):
                raise ValueError(f'W12 trace invalid: {outcome.returncode} {outcome.stderr[:400]} {outcome.stdout[:90]}')
        finally:
            engine.sh(['rm', '-f', helper], check=False, timeout=30)
    print(layout, 'trace bytes', result.stat().st_size, flush=True)


runner.resource_phase = traced
try:
    for index, layout in enumerate(('full-bind',)):
        if shutil.disk_usage(runner.REPO).free < 16 * 1024**3:
            raise ValueError('W12 disk floor')
        runner.wait_for_quiet_host(4., 120.)
        trial = runner.run_one(ctx, 'ctrs', 'W12', 'warm', order_index=index, keep_warm=True,
                               slot=layout, layout=layout)
        if not trial['correctness']['ok'] or trial['validation_errors']:
            raise ValueError(trial['validation_errors'])
        print(layout, trial['correctness'], flush=True)
finally:
    runner.resource_phase = phase
    for engine in ctx.engines.values():
        try:
            if engine.name == 'ctrs' and engine.proc is not None:
                text = (engine.dir / 'daemon.log').read_text(errors='replace')
                lines = [line for line in text.splitlines() if 'test gate suppressed bind mount change notifications' in line]
                (directory / 'gate-receipt.json').write_text(json.dumps({'suppression_log': lines[-3:]}) + '\n')
                if not lines:
                    raise ValueError('owned daemon did not report notification suppression')
        finally:
            engine.stop()
