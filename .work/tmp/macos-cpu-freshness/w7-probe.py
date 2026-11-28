import ctypes
from importlib.util import module_from_spec, spec_from_file_location
import json
from pathlib import Path
import secrets
import shutil
import time

import diagnostic_signals
import macos_counters
import runner


diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / 'target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '634d3e78323239c69b058b5a0275f972f4e5c975464acf55a3c44b002eeb20f8'
floor = 16 * 1024**3
run_id = 'w7-fresh-host-ticks-' + secrets.token_hex(3)
ctx = runner.RunContext(run_id)
ctx.resource_lane = 'installed-default'
ctx.design = 'host-counter-diagnostic'
engine = runner.Engine('ctrs', run_id, resource_lane=ctx.resource_lane)
ctx.engines['ctrs'] = engine
print(ctx.results_dir, flush=True)

assert Path(macos_counters.__file__).resolve() == runner.BENCH / 'macos_counters.py'
old_source = Path(__file__).with_name('legacy-macos_counters.py')
spec = spec_from_file_location('macos_counters_legacy', old_source)
legacy = module_from_spec(spec)
spec.loader.exec_module(legacy)
current = macos_counters.host_cpu_ticks
samples = []
lib = ctypes.CDLL('/usr/lib/libSystem.B.dylib')
start_free = shutil.disk_usage(runner.REPO).free
assert start_free > floor


def observe():
    start = time.monotonic()
    old = legacy.host_cpu_ticks(lib)
    between = time.monotonic()
    new = current(lib)
    end = time.monotonic()
    samples.append({'start': start, 'between': between, 'end': end, 'old': old, 'new': new})
    return new


try:
    runner.wait_for_quiet_host(4., 120.)
    engine.ensure_up()
    assert engine.proc is not None and engine.proc.poll() is None
    for app in runner.W7_APPS.values():
        for image in ('builder_image', 'runtime_image'):
            engine.sh(['image', 'inspect', app[image]])
    macos_counters.host_cpu_ticks = observe
    result = runner.run_one(ctx, 'ctrs', 'W7', 'warm', keep_warm=True)
    assert result['correctness']['ok'] and not result['validation_errors'], result['validation_errors']
    assert len(result['correctness']['checks']) == 25 and all(result['correctness']['checks'].values())
    assert result['resources']['engine']['ncpu'] == 9 and len(result['resources']['phases']) == 12
    assert len(samples) == 24
    cert = {}
    for index, (name, phase) in enumerate(result['resources']['phases'].items()):
        start, end = samples[2 * index:2 * index + 2]
        assert start['end'] <= phase['operation_started_monotonic']
        assert phase['operation_ended_monotonic'] <= end['start']
        old_busy = macos_counters.busy_cores(start['old'], end['old'], 10)
        new_busy = macos_counters.busy_cores(start['new'], end['new'], 10)
        assert new_busy == phase['host_busy_cores']
        assert phase['host_cpu_tick_samples']['before']['ticks'] == start['new']
        assert phase['host_cpu_tick_samples']['after']['ticks'] == end['new']
        cert[name] = {'before': start, 'after': end, 'old_busy_cores': old_busy,
                      'new_busy_cores': new_busy, 'wall_s': phase['operation_wall_seconds']}
    receipt = {'start_free_bytes': start_free, 'end_free_bytes': shutil.disk_usage(runner.REPO).free,
               'paired_samples': cert}
    (ctx.results_dir / 'counter-comparison.json').write_text(json.dumps(receipt, indent=2) + '\n')
    print(f"all build checks passed; host samples for {sum(x['new_busy_cores'] is not None for x in cert.values())} of 12 phases",
          flush=True)
finally:
    macos_counters.host_cpu_ticks = current
    engine.stop()
