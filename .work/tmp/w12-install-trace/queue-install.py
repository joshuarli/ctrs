from contextlib import contextmanager
import gzip
from pathlib import Path
import runpy
import shutil
import subprocess

import runner


probe = runpy.run_path(str(Path(__file__).with_name('queue-control.py')))
ctx = probe['ctx']
ctx.resource_lane = 'installed-default'
ctx.design = 'virtiofs-queue-attribution'
engine = probe['engine']
ctx.engines['ctrs'] = engine
helper = probe['helper']
run = ctx.results_dir
phase = runner.resource_phase
tag = probe['marker']


@contextmanager
def traced(phase_engine, rec, section):
    if section != 'install':
        with phase(phase_engine, rec, section):
            yield
        return
    assert phase_engine is engine and engine.proc is not None and engine.proc.poll() is None
    assert shutil.disk_usage(runner.REPO).free >= 16 * 1024**3
    image = runner.prepare_pinned_stack(engine, run / 'helper-image.json')[0]['api']
    engine.sh(['run', '--detach', '--network', 'none', '--pull=never', '--name', helper,
               '--label', probe['label'], '--privileged', '--entrypoint', 'python3', image,
               '-c', 'import time; time.sleep(240)'])
    try:
        buffer_kib = 163840 if probe['workqueue'] else 131072
        setup = probe['setup'].replace('echo 4096 >', f'echo {buffer_kib} >')
        sample = engine.sh(['exec', helper, 'sh', '-c', setup, 'sh', tag], check=False)
        (run / 'setup.txt').write_text(sample.stdout + sample.stderr)
        assert sample.returncode == 0, sample.stderr
        with phase(engine, rec, section):
            yield
        print('install complete; collecting queue trace', flush=True)
        script = 'set -o pipefail\ncollect() {\n' + probe['collect'] + '\n}\ncollect "$@" | gzip -1'
        with (run / 'install.trace.gz').open('wb') as trace:
            subprocess.run([runner.DOCKER, 'exec', helper, 'sh', '-c', script, 'sh', tag],
                           env=engine.env(), stdout=trace, check=True, timeout=150)
        with gzip.open(run / 'install.trace.gz', 'rt') as trace:
            assert trace.readline() == 'LOST 0\n', 'queue trace overflow'
        print('trace saved; verifying rest of workspace workflow', flush=True)
    finally:
        try:
            engine.sh(['exec', helper, 'sh', '-c', probe['clear'], 'sh', tag])
        finally:
            engine.sh(['rm', '-f', helper])


runner.resource_phase = traced
try:
    runner.wait_for_quiet_host(4., 120.)
    record = runner.run_one(ctx, 'ctrs', 'W12', 'warm', keep_warm=True, layout='full-bind')
    assert record['correctness']['ok'] and not record['validation_errors'], record['validation_errors']
    assert record['cpu_accounting'] == {'complete': True, 'nat_connections': 0}
    assert record['resources']['engine']['ncpu'] == 9
    assert shutil.disk_usage(runner.REPO).free >= 16 * 1024**3
    print('completed exact W12 workspace workflow', flush=True)
finally:
    runner.resource_phase = phase
    engine.stop()
