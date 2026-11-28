#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w12-native-fds"
release="$root/.work/wt/mac-layer-release"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset CTRS_CPUS CTRS_MEMORY_MIB DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
tail_start='Sun Nov 22 20:05:43 2026'
[[ "$(ps -p 78768 -o lstart= | xargs)" == "$tail_start" ]]
[[ "$(ps -p 78768 -o command= | xargs)" == 'zsh .work/tmp/w8-clean-retry/queue.sh' ]]
printf 'Waiting for the Mac queue before the W12 inode and descriptor repeat.\n'
while [[ "$(ps -p 78768 -o lstart= | xargs)" == "$tail_start" &&
         "$(ps -p 78768 -o state= | xargs)" != Z* ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse --short HEAD)" = 321bf68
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
from macos_counters import Counters
import os
import resource
import subprocess
import sys

import mixed_resources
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

def descriptor_snapshot_self_check():
    pid = os.getpid()
    manifest = {'required_processes': [{'pid': pid,
        'kernel_start_identity': Counters().read(pid)['kernel_start_identity']}]}
    baseline = mixed_resources.fd_snapshot(manifest)
    if baseline['status'] != 'ok':
        raise RuntimeError(f'baseline fd snapshot failed: {baseline}')
    target = 105_088
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft != resource.RLIM_INFINITY and soft < target + 256:
        resource.setrlimit(resource.RLIMIT_NOFILE, (target + 256, hard))
    fds = [os.open('/dev/null', os.O_RDONLY)]
    try:
        for _ in range(target - 1):
            fds.append(os.dup(fds[0]))
        observed = mixed_resources.fd_snapshot(manifest)
        if observed['status'] != 'ok' or observed['total'] != baseline['total'] + target:
            raise RuntimeError(f'large fd snapshot failed: {observed}')
    finally:
        for fd in fds:
            os.close(fd)
    after = mixed_resources.fd_snapshot(manifest)
    if after['status'] != 'ok' or after['total'] != baseline['total']:
        raise RuntimeError(f'cleanup fd snapshot failed: {after}')
    receipt = {'baseline': baseline, 'observed': observed, 'added': target, 'after': after}
    (scratch / 'native-fd-self-check.json').write_text(json.dumps(receipt, indent=2) + "\n")
    print('Native descriptor self-check:', target, 'additional exact descriptors.', flush=True)

descriptor_snapshot_self_check()

def observe(engine, probe, cap, record_path, boundary, *, include_vm=False):
    counts = engine.sh(['exec', probe, 'cat', '/proc/ctrs/fuse_inodes'], timeout=30)
    live, bound = map(int, counts.stdout.split())
    values = subprocess.check_output(
        ['sysctl', '-n', 'kern.num_files', 'kern.maxfiles', 'kern.maxfilesperproc'],
        text=True, timeout=5)
    used, limit, per_process_limit = map(int, values.split())
    observation = {'boundary': boundary, 'live_inodes': live, 'cap': bound,
                   'host_open_files': used, 'host_file_limit': limit,
                   'host_per_process_limit': per_process_limit}
    try:
        if include_vm:
            vm, = [proc for proc in engine.measurement_identity['required_processes']
                   if proc['role'] == 'vm']
            pid, started = vm['pid'], vm['kernel_start_identity']
            snapshot = mixed_resources.fd_snapshot({'engine': 'ctrs', 'required_processes': [vm]})
            observation['vm_descriptor_snapshot'] = snapshot
            if snapshot['status'] != 'ok' or len(snapshot['processes']) != 1 or snapshot['total'] <= 0:
                raise ValueError(f'owned VM descriptor snapshot unavailable: {snapshot}')
            fds = snapshot['total']
            observation.update(vm_pid=pid, vm_kernel_start_identity=started, vm_open_fds=fds)
    finally:
        with record_path.open('a') as stream:
            stream.write(json.dumps(observation) + '\n')
    if live < 0 or bound != cap:
        raise ValueError(f'unexpected live inode count or knob: {live} {bound}')
    if limit - used < 2 * 98_304:
        raise ValueError(f'host file table headroom fell below two candidate thresholds: {used}/{limit}')
    if include_vm and per_process_limit - fds < 98_304:
        raise ValueError(f'owned VM descriptor headroom fell below one candidate threshold: {fds}/{per_process_limit}')
    return observation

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
        snapshots = ctx.results_dir / 'inode-descriptors.jsonl'
        created = False

        @contextmanager
        def instrumented(active, record, name):
            with phase(active, record, name):
                yield
            if name in ('setup', 'install', workspace.INSTALL_VERIFICATION, 'test-discovery', 'branch-switch', 'cleanup'):
                seen[name] = observe(active, probe, cap, snapshots, name, include_vm=True)

        try:
            engine.ensure_up()
            if engine.proc is None or engine.proc.poll() is not None:
                raise RuntimeError('expected an owned ctrs daemon')
            workspace.ensure_image(engine, image, spec)
            engine.sh(['run', '-d', '--name', probe, '--label', f'dev.ctrs.campaign.run={run}',
                       '--privileged', '--network', 'none', '--pull=never',
                       '--entrypoint', 'sleep', image, 'infinity'])
            created = True
            seen['original'] = observe(engine, probe, 65536, snapshots, 'original')
            engine.sh(['exec', probe, 'sh', '-ec', f'printf "%s\\n" {cap} > /proc/ctrs/fuse_inodes'])
            seen['before_work'] = observe(engine, probe, cap, snapshots, 'before_work')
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
