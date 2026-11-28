#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w12-measurement"
release="$root/.work/wt/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset CTRS_CPUS CTRS_MEMORY_MIB DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
printf 'Waiting for the signed Mac replay queue before the W12 inode cap probe.\n'
while [[ "$(ps -p 46756 -o lstart= | xargs)" == "Sun Nov 22 12:01:18 2026" ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse HEAD)" = fa72716f7599aff7c3ee7231c1188b1a17a5f200
test -z "$(git -C "$lane" status --porcelain)"
codesign --verify --strict "$release/target/release/ctrs"
spec="$lane/bench/native/fixtures/w12/workload.json"
printf '%s  %s\n' \
    10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
    19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
    fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" \
    "$(jaq -r .source.sha256 "$spec")" "$root/.work/tmp/kutt.tar.gz" \
    "$(jaq -r .prepared_image.archive_sha256 "$spec")" "$root/.work/tmp/w12-image.tar" | shasum -a 256 -c
perf-gate-ready -1
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$lane/bench/native"
scratch=$(mktemp -d "$TMPDIR/w12i.XXXXXX")
printf 'Private W12 inode-cap directory %s\n' "$scratch"
exec python3 - "$root" "$release" "$scratch" <<'PY'
from contextlib import contextmanager
from pathlib import Path
import json
import subprocess
import sys

import reporting
import runner
import workspace

root, release, scratch = map(Path, sys.argv[1:])
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
runner.DOCKER = runner.find_docker()
workspace.INPUTS = root / '.work/tmp'
spec = workspace.source_contract()
image = spec['prepared_image']['ctrs_id']
phase = runner.resource_phase
audit = []
session = scratch.name.rsplit('.', 1)[-1]

def observe(engine, probe, cap):
    live, bound = map(int, engine.sh(['exec', probe, 'cat', '/proc/ctrs/fuse_inodes'], timeout=30).stdout.split())
    if bound != cap or live > cap + 16384:
        raise ValueError(f'unexpected live inode count or cap: {live} {bound}')
    used, limit = map(int, subprocess.check_output(['sysctl', '-n', 'kern.num_files', 'kern.maxfiles'], text=True).split())
    if limit - used < 2 * 98304:
        raise ValueError(f'host file table headroom fell below two candidate caps: {used}/{limit}')
    return {'live_inodes': live, 'cap': bound, 'host_open_files': used, 'host_file_limit': limit}

for pair, order in enumerate(((65536, 98304), (98304, 65536)), 1):
    for cap in order:
        run = f'w12-inode-cap-{session}-{pair}-{cap}'
        ctx = runner.RunContext(run)
        ctx.resource_lane = 'installed-default'
        ctx.design = 'w12-inode-cap-diagnostic'
        engine = runner.Engine('ctrs', run, fresh_dir=scratch / f'{pair}-{cap}',
                               resource_lane=ctx.resource_lane)
        ctx.engines['ctrs'] = engine
        probe = f'inode-cap-{session}-{pair}-{cap}'
        seen = {}
        created = False

        @contextmanager
        def instrumented(active, record, name):
            with phase(active, record, name):
                yield
            if name in ('setup', 'install', workspace.INSTALL_VERIFICATION, 'test-discovery', 'branch-switch'):
                seen[name] = observe(active, probe, cap)

        try:
            engine.ensure_up()
            if engine.proc is None or engine.proc.poll() is not None:
                raise RuntimeError('expected an owned ctrs daemon')
            workspace.ensure_image(engine, image, spec)
            engine.sh(['run', '-d', '--name', probe, '--label', f'dev.ctrs.campaign.run={run}',
                       '--privileged', '--network', 'none', '--pull=never',
                       '--entrypoint', 'sleep', image, 'infinity'])
            created = True
            seen['original'] = observe(engine, probe, 65536)
            engine.sh(['exec', probe, 'sh', '-ec', f'printf "%s\\n" {cap} > /proc/ctrs/fuse_inodes'])
            seen['before_work'] = observe(engine, probe, cap)
            runner.wait_for_quiet_host(4., 1800.)
            runner.resource_phase = instrumented
            result = runner.run_one(ctx, 'ctrs', 'W12', 'warm', keep_warm=True, layout='full-bind')
            if not result['correctness']['ok'] or result['validation_errors']:
                raise RuntimeError(f'W12 cap {cap} failed {ctx.jsonl}: {result["validation_errors"]}')
            row = {'pair': pair, 'cap': cap, 'raw': str(ctx.jsonl), 'snapshots': seen,
                   'contention': reporting.host_contended(result), 'metrics': result['metrics']}
            audit.append(row)
            (scratch / 'comparison.json').write_text(json.dumps(audit, indent=2) + '\n')
            print(json.dumps(row), flush=True)
        finally:
            runner.resource_phase = phase
            try:
                if created:
                    owner = engine.sh(['inspect', '--format', '{{ index .Config.Labels "dev.ctrs.campaign.run" }}', probe]).stdout.strip()
                    if owner != run:
                        raise ValueError('inode probe ownership changed')
                    engine.sh(['rm', '-f', probe])
            finally:
                engine.stop()
PY
