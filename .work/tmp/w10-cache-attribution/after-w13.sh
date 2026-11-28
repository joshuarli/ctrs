#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w10-recovery-inputs"
logs="$root/.work/tmp/w10-cache-attribution"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset CTRS_CPUS CTRS_MEMORY_MIB DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
printf 'Waiting for the serial native queue before the W10 API trace.\n'
while [[ "$(ps -p 8486 -o lstart= | xargs)" == "Sun Nov 22 10:53:08 2026" ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse HEAD)" = ca24addf46833599bf8bd9d9c5d50a4407f84150
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$root/target/release/ctrs"
printf '%s  %s\n' \
    d59eff1a7f5576a7d49e6e5edf0d5d64740fdc0f49c8e4729ce344d08c534796 "$root/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$root/guest/out/Image" \
    fbed2ff9c71d46718d9e55993e54cfab0ee72b349dcd9cfc6f735a310ab6954d "$root/guest/out/initramfs.cpio" | shasum -a 256 -c
perf-gate-ready -1
export CTRS_LOG=debug CTRS_GUEST_DIR="$root/guest/out" PYTHONPATH="$lane/bench/native"
python3 - "$root" "$logs" <<'PY'
import importlib.util
import json
from pathlib import Path
import secrets
import shutil
import sys
import runner

root, logs = map(Path, sys.argv[1:3])
spec = importlib.util.spec_from_file_location('current_recovery_trace', root / 'bench/native/recovery_trace.py')
trace = importlib.util.module_from_spec(spec)
spec.loader.exec_module(trace)
runner.WORK = root / '.work/native-perf'
runner.RESULTS = runner.WORK / 'results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = root / 'target/release/ctrs'
runner.DOCKER = runner.find_docker()
engine_dir = runner.WORK / 'engines/ctrs-warm'
daemon_log = engine_dir / 'daemon.log'
previous = daemon_log.stat().st_size if daemon_log.exists() else 0

compose = runner.Engine.compose
backends = {}

def observe_backend(engine, project, env_extra, override, phase):
    if engine.proc is None or engine.proc.poll() is not None:
        raise ValueError('expected the debug daemon launched by this trial')
    found = compose(engine, project, ['ps', '-q', 'api'], env_extra=env_extra, timeout=30, override=override)
    if found.returncode != 0:
        raise ValueError('could not find the owned API')
    api, = found.stdout.split()
    container, = json.loads(engine.sh(['inspect', '--', api], timeout=30).stdout)
    backends[phase] = trace.api_backend(container, project)

def capture_compose(engine, project, args, env_extra=None, timeout=300, *, override=None):
    if args[:1] == ['down'] and 'before' in backends:
        try:
            observe_backend(engine, project, env_extra, override, 'after')
        except (ValueError, KeyError) as error:
            backends['error'] = str(error)
    result = compose(engine, project, args, env_extra=env_extra, timeout=timeout, override=override)
    if args[:2] == ['up', '-d'] and result.returncode == 0:
        try:
            observe_backend(engine, project, env_extra, override, 'before')
        except (ValueError, KeyError) as error:
            backends['error'] = str(error)
    return result

runner.Engine.compose = capture_compose
ctx = runner.RunContext('w10-refusal-cache-' + secrets.token_hex(6))
ctx.design = 'recovery-attribution-diagnostic'
ctx.resource_lane = 'installed-default'
print(f'results: {ctx.jsonl}', flush=True)
try:
    record = runner.run_one(ctx, 'ctrs', 'W10', 'warm', seed=11,
                            concurrency=8, duration=20., interrupt_service='api')
finally:
    if daemon_log.exists():
        with daemon_log.open('rb') as source, (logs / 'daemon-events.log').open('wb') as destination:
            source.seek(previous)
            shutil.copyfileobj(source, destination)
print(json.dumps({'correctness': record['correctness'], 'errors': record['validation_errors']}, indent=2))
if not record['correctness']['ok'] or record['validation_errors']:
    raise SystemExit(1)
(logs / 'api-backends.json').write_text(json.dumps(backends, indent=2) + '\n')
if backends.get('error') or not backends.get('before') or backends.get('after') != backends['before']:
    raise SystemExit('the owned API endpoint was not confirmed before and after recovery')
trial, = (ctx.results_dir / 'trials').glob('*-ctrs-W10-warm')
timeline = json.loads((trial / 'timeline.json').read_text())
attempts = [json.loads(line) for line in (trial / 'attempts.jsonl').read_text().splitlines()]
events = (logs / 'daemon-events.log').read_text().splitlines()
correlated = trace.refusal_recovery_trace(timeline, attempts, events, backends['before'])
(logs / 'correlated-cache-events.json').write_text(json.dumps(correlated, indent=2) + '\n')
PY
rg 'guest refusal cach' "$logs/daemon-events.log" > "$logs/cache-events.log" || test "$?" = 1
perf-gate-ready -1
