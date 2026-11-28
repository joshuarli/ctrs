import json
from pathlib import Path
import secrets
import subprocess
import sys

import diagnostic_signals
import runner

diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / '.work/wt/mac-layer-release/target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'
root = Path(__file__).resolve().parent
name = 'w2clock-' + secrets.token_hex(3)
directory = runner.RESULTS / name
directory.mkdir()
print(directory, flush=True)
probe = root / 'waits.py'
source = runner.RATE_LOAD_PY
source_hash = runner.sha256_file(source)
script = probe.read_text()
injection = """import types
rate = types.ModuleType('rate')
exec(compile(FIXTURE, 'v3.py', 'exec'), rate.__dict__)
"""
embedded = 'FIXTURE = ' + repr(source.read_text()) + '\n' + script.replace(
    "source = Path(sys.argv[2])\nspec = importlib.util.spec_from_file_location('rate', source)\nrate = importlib.util.module_from_spec(spec)\nspec.loader.exec_module(rate)",
    injection,
)
with (directory / 'checks.jsonl').open('x') as out:
    def record(engine, cfg, raw):
        row = {'engine': engine, 'requested_timer_slack_ns': cfg,
               'fixture_sha256': source_hash, **json.loads(raw)}
        assert row['samples'] == 10000
        print(json.dumps(row), file=out, flush=True)
        print(json.dumps(row), flush=True)

    for tag in ('ctrs', 'orbstack'):
        engine = runner.Engine(tag, name, resource_lane='installed-default')
        try:
            engine.ensure_up()
            refs, pins = runner.prepare_pinned_stack(engine, directory / (tag + '-images.json'))
            for cfg in (0, 1000):
                raw = engine.sh(['run', '--rm', '--pull=never', '--network', 'none',
                       '--name', name + '-' + tag, '--label', 'dev.ctrs.campaign.run=' + name,
                       '--entrypoint', 'python3', refs['api'], '-c', embedded, str(cfg)],
                       timeout=75).stdout
                record(tag, cfg, raw)
        finally:
            engine.sh(['rm', '-f', name + '-' + tag], check=False, timeout=30)
            engine.stop()
    record('macos', 0, subprocess.check_output([sys.executable, probe, '0', source], text=True, timeout=30))
