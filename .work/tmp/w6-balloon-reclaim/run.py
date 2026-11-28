from pathlib import Path
import json
import os
import sys
import time
import uuid

import collect
import runner

MIB = 1 << 20
QUIET_SECONDS = 150
GUEST_FIELDS = {'MemTotal', 'MemAvailable', 'Cached', 'SReclaimable', 'AnonPages', 'Balloon'}
INTEGER_FIELDS = ('NCPU', 'CtrsMemoryCeiling', 'CtrsMemoryTarget', 'CtrsMemoryUsed', 'CtrsOomKills')
INFO_FIELDS = (*INTEGER_FIELDS, 'CtrsMemoryStall', 'CtrsVmAwake')
OWNER_LABEL = 'dev.ctrs.campaign.run'


def append_json(path, record):
    with path.open('a') as output:
        print(json.dumps(record), file=output)


def guest_meminfo(engine, owner):
    cp = engine.sh(['run', '--rm', '--pull=never', '--network', 'none', '--label',
                    OWNER_LABEL + '=' + owner, '--entrypoint', 'cat',
                    runner.W6_IMAGE, '/proc/meminfo'], timeout=90)
    counters = {}
    for line in cp.stdout.splitlines():
        name, sep, value = line.partition(':')
        if sep and name in GUEST_FIELDS:
            number, unit = value.split()
            if unit != 'kB' or (amount := int(number)) < 0:
                raise ValueError(f'invalid guest meminfo counter {name}')
            counters[name] = amount
    if counters.keys() != GUEST_FIELDS:
        raise ValueError(f'missing guest meminfo fields: {sorted(GUEST_FIELDS - counters.keys())}')
    return counters


def sample(engine, out, stage, elapsed):
    boundary = collect.cpu_boundary(engine.measurement_identity)
    if boundary['errors']:
        raise ValueError(boundary['errors'])
    info = engine.docker_json('/info', background=True)
    if not info or info.get('CtrsVmAwake') is not True:
        raise ValueError('missing running ctrs memory counters')
    for field in INTEGER_FIELDS:
        if type(info.get(field)) is not int or info[field] < 0:
            raise ValueError(f'invalid running ctrs memory counter {field}')
    stall = info.get('CtrsMemoryStall')
    if type(stall) not in (int, float) or not 0 <= stall <= 100:
        raise ValueError('invalid running ctrs memory counter CtrsMemoryStall')
    if info['CtrsMemoryCeiling'] != 8192 * MIB or info['NCPU'] != 9 or info['CtrsOomKills']:
        raise ValueError('unexpected VM sizing or OOM')
    append_json(out, {'stage': stage, 'elapsed_seconds': elapsed,
                      'info': {key: info[key] for key in INFO_FIELDS},
                      'ownership_sample': boundary})


def verify_work(ctx, engine, state):
    ctx.workload_id = ctx.run_id + ':same-uncached-work'
    rec = runner.trial_w6(ctx, engine, state)
    ctx.write(rec)
    checks = rec['correctness']['checks']
    if (not rec['correctness']['ok'] or
            not all(checks.get(key) for key in ('build_rust', 'build_zlib', 'artifact_rust', 'artifact_zlib'))):
        raise ValueError(rec['validation_errors'])
    want = ctx.provenance['build_outputs']
    processes = {proc['role']: proc for proc in engine.measurement_identity.get('required_processes', ())}
    if set(processes) != {'daemon', 'vm'} or processes['daemon']['executable']['sha256'] != want['ctrs_binary_sha256']:
        raise ValueError('owned W6 daemon must use the pinned binary')
    booted = {Path(asset['path']).name: asset['sha256'] for asset in processes['vm']['boot_assets']}
    expected = {name: runner.sha256_file(Path(os.environ['CTRS_GUEST_DIR']) / name)
                for name in ('Image', 'initramfs.cpio')}
    if booted != expected:
        raise ValueError('owned W6 VM must use the pinned kernel and initramfs')
    return tuple(rec['metrics'][f'artifact_{name}_sha256'] for name in ('rust', 'zlib'))


def main(root, release):
    runner.WORK = root / '.work/native-perf'
    runner.RESULTS = runner.WORK / 'results'
    runner.HOLD = root / '.work/tmp/hold'
    runner.HOLDS = root / '.work/tmp/holds'
    runner.W6_DIR = root / 'bench/native/fixtures/w6'
    runner.CTRS_BIN = release / 'target/release/ctrs'
    runner.DOCKER = runner.find_docker()
    for source in (runner.W6_RUST_SOURCE, runner.W6_ZLIB_SOURCE):
        if runner.sha256_file(runner.W6_DIR / source['file']) != source['sha256']:
            raise ValueError('W6 source archive differs from pin')
    build_files = (runner.W6_DIR / 'Dockerfile', runner.W6_DIR / 'rust/Dockerfile')
    if any(build_file.read_bytes() !=
           (Path(runner.__file__).parent / 'fixtures/w6' / build_file.relative_to(runner.W6_DIR)).read_bytes()
           for build_file in build_files):
        raise ValueError('W6 build instructions differ from the pinned harness')
    run_id = 'w6-balloon-' + uuid.uuid4().hex[:10]
    ctx = runner.RunContext(run_id)
    ctx.resource_lane = 'installed-default'
    ctx.design = 'w6-balloon-diagnostic'
    print('results:', ctx.results_dir)
    append_json(ctx.results_dir / 'plan.jsonl', {
        'grace_seconds_order': [120, 0], 'non_sleeping_quiet_seconds': QUIET_SECONDS,
        'work': 'uncached rust and zlib before quiet and after quiet',
        'storage': 'reused campaign warm store; same artifacts and build settings',
        'scope': 'one mechanism comparison; source and binary pinned; no timing inference',
        'provenance': ctx.provenance,
        'driver_sha256': runner.sha256_file(Path(__file__)),
    })
    receipts = []
    for grace in (120, 0):
        engine = runner.Engine('ctrs', run_id, resource_lane=ctx.resource_lane, config_overrides={
            'CTRS_IDLE_SECS': '0', 'CTRS_BALLOON_QUIET_SECS': str(grace)})
        ctx.workload_params = {'grace_seconds': grace, 'auto_sleep': False, 'resource_lane': ctx.resource_lane}
        out = ctx.results_dir / f'quiet-{grace}.jsonl'
        try:
            engine.ensure_up()
            if engine.proc is None:
                raise RuntimeError('refusing to adopt an existing daemon')
            for image in (runner.W6_IMAGE, runner.W6_RUST_IMAGE):
                engine.sh(['image', 'inspect', image])
            receipt = verify_work(ctx, engine, f'grace-{grace}-first-build')
            receipts.append(receipt)
            append_json(out, {'stage': 'initial-guest', 'meminfo_kib': guest_meminfo(engine, run_id)})
            started = time.monotonic()
            for elapsed in range(0, QUIET_SECONDS + 1, 5):
                time.sleep(max(0, started + elapsed - time.monotonic()))
                sample(engine, out, 'quiet', time.monotonic() - started)
            append_json(out, {'stage': 'final-guest', 'meminfo_kib': guest_meminfo(engine, run_id)})
            receipts.append(verify_work(ctx, engine, f'grace-{grace}-next-build'))
            print(f'{grace}s grace: quiet interval and both artifact checks passed')
        finally:
            engine.stop()
    if any(receipt != receipts[0] for receipt in receipts):
        raise ValueError('W6 artifacts differ among build and next-use trials')


if __name__ == '__main__':
    main(*map(Path, sys.argv[1:]))
