import json
from pathlib import Path
import secrets

import diagnostic_signals
import reporting
import runner


diagnostic_signals.install_cleanup_signals()
work = Path(__file__).resolve().parent
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = work / 'ctrs'
root = runner.REPO / '.work/tmp/w11-combined-reclaim/engine'
assert (root / 'data/vm/data.img').is_file()
archive = runner.REPO / '.work/tmp/w10-recovery-cohorts/w4-worker.tar'
assert runner.sha256_file(archive) == 'de1778215fc772400d03eb365fbdde325a04a676d03a03fc04eeab700872fd1b'
original = 'base-20261122T143625-9f92'
source_row = json.loads((runner.RESULTS / original / 'trials.jsonl').read_text().splitlines()[0])
redis_ref = source_row['workload_params']['redis_ref']
assert redis_ref == runner.W4_IMAGE
run_id = 'w4-confirmation-' + secrets.token_hex(4)
ctx = runner.RunContext(run_id)
ctx.resource_lane = 'installed-default'
rebuilt = ctx.provenance['build_outputs']
expected = dict(source_row['provenance']['build_outputs'], ctrs_binary_sha256='553c8da4fa9874d30fe30f62cdd60eb5ecf37ba7011f8210d15433b9e57c7170')
assert rebuilt == expected, rebuilt
ctrs = runner.Engine('ctrs', run_id, fresh_dir=root, resource_lane='installed-default')
orb = runner.Engine('orbstack', run_id, resource_lane='installed-default')
ctx.engines.update(ctrs=ctrs, orbstack=orb)
print(ctx.results_dir, flush=True)

try:
    ctrs.ensure_up()
    assert ctrs.proc is not None and ctrs.proc.poll() is None
    assert not ctrs.sh(['ps', '-aq']).stdout.strip()
    competitor_running_before = len(orb.sh(['ps', '-q']).stdout.splitlines())
    if ctrs.sh(['image', 'inspect', runner.W4_LATENCY_IMAGE], check=False).returncode:
        ctrs.sh(['image', 'load', '--input', str(archive)], timeout=120)
    if ctrs.sh(['image', 'inspect', redis_ref], check=False).returncode:
        ctrs.sh(['image', 'pull', redis_ref], timeout=180)
    inputs = {}
    for name, engine in ctx.engines.items():
        worker, redis, receipt = runner.pipeline_image_inputs(engine, runner.W4_LATENCY_IMAGE, redis_ref)
        assert receipt == source_row['paired_inputs'], name
        inputs[name] = {'worker': worker, 'redis': redis, 'receipt': receipt}
    print('both pipeline image receipts matched, starting pairs', flush=True)
    for pair in range(1, 11):
        runner.wait_for_quiet_host(4.0, 180.0)
        order = ('ctrs', 'orbstack') if pair % 2 else ('orbstack', 'ctrs')
        for index, name in enumerate(order):
            record = runner.run_one(ctx, name, 'W4', 'warm', keep_warm=True, pair_id=pair,
                                    order_index=index, slot='a' if name == 'ctrs' else 'b', pinned_pipeline_inputs=True)
            assert record['correctness']['ok'] and not record['validation_errors'], record['validation_errors']
            assert reporting.host_contended(record) is None
            assert record['paired_inputs'] == source_row['paired_inputs']
            assert all(record['metrics'][f'jobs_at_{workers}'] == 200 for workers in (1, 4, 16))
            assert record['resources']['engine']['ncpu'] == 9
            assert len(record['resources']['phase_receipts']) == 3 and not record['resources'].get('phase_receipt_error')
            if name == 'ctrs':
                assert record['cpu_accounting'] == {'complete': True, 'nat_connections': 0}
            print(f'{pair} {name}: 600 exact jobs', flush=True)
    competitor_running_after = len(orb.sh(['ps', '-q']).stdout.splitlines())
    (ctx.results_dir / 'image-admission.json').write_text(json.dumps({'inputs': inputs,
        'orbstack_running_containers_before': competitor_running_before,
        'orbstack_running_containers_after': competitor_running_after}, indent=2) + '\n')
finally:
    if ctrs.proc is not None:
        ctrs.proc.terminate()
        assert ctrs.proc.wait(timeout=30) == 0
