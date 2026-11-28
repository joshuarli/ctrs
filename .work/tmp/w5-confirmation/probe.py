import json
from pathlib import Path
import secrets
import subprocess

import diagnostic_signals
import reporting
import runner
import watch_loop


diagnostic_signals.install_cleanup_signals()
work = Path(__file__).resolve().parent
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / '.work/wt/mac-layer-release/target/release/ctrs'
root = runner.REPO / '.work/tmp/w11-combined-reclaim/engine'
assert (root / 'data/vm/data.img').is_file()
original = 'base-20261122T123236-7047'
source_row = json.loads((runner.RESULTS / original / 'trials.jsonl').read_text().splitlines()[0])
source_archive = runner.WORK / 'inputs' / 'marked-15.0.12.tar.gz'
source = watch_loop.pinned_source(source_archive)
run_id = 'w5-confirmation-' + secrets.token_hex(4)
ctx = runner.RunContext(run_id)
ctx.resource_lane = 'installed-default'
assert ctx.provenance['build_outputs'] == source_row['provenance']['build_outputs'], ctx.provenance
ctrs = runner.Engine('ctrs', run_id, fresh_dir=root, resource_lane='installed-default')
orb = runner.Engine('orbstack', run_id, resource_lane='installed-default')
ctx.engines.update(ctrs=ctrs, orbstack=orb)
print(ctx.results_dir, flush=True)


def transfer_image():
    with (work / 'image-save.stderr').open('wb') as save_error, (work / 'image-load.log').open('wb') as load_output:
        producer = subprocess.Popen([runner.DOCKER, 'image', 'save', watch_loop.IMAGE], env=orb.env(),
                                    stdout=subprocess.PIPE, stderr=save_error)
        try:
            consumer = subprocess.run([runner.DOCKER, 'image', 'load'], env=ctrs.env(), stdin=producer.stdout,
                                      stdout=load_output, stderr=subprocess.STDOUT, timeout=180)
            producer.stdout.close()
            if consumer.returncode != 0 or producer.wait(timeout=15) != 0:
                raise RuntimeError('pinned watch image transfer failed')
        finally:
            producer.stdout.close()
            if producer.poll() is None:
                producer.terminate()
                try:
                    producer.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    producer.kill()
                    producer.wait(timeout=10)


try:
    ctrs.ensure_up()
    assert ctrs.proc is not None and ctrs.proc.poll() is None
    assert not ctrs.sh(['ps', '-aq']).stdout.strip()
    competitor_running_before = len(orb.sh(['ps', '-q']).stdout.splitlines())
    images = {'orbstack': watch_loop.check_image(orb, source)}
    if ctrs.sh(['image', 'inspect', watch_loop.IMAGE], check=False).returncode:
        transfer_image()
    images['ctrs'] = watch_loop.check_image(ctrs, source)
    for name, inputs in images.items():
        assert {key: inputs[key] for key in source_row['paired_inputs']} == source_row['paired_inputs'], name
    print('both watch image and source receipts matched, starting pairs', flush=True)
    for pair in range(1, 11):
        runner.wait_for_quiet_host(4.0, 180.0)
        order = ('ctrs', 'orbstack') if pair % 2 else ('orbstack', 'ctrs')
        for index, name in enumerate(order):
            record = runner.run_one(ctx, name, 'W5', 'warm', keep_warm=True, pair_id=pair,
                                    order_index=index, slot='a' if name == 'ctrs' else 'b', iters=60)
            assert record['correctness']['ok'] and not record['validation_errors'], record['validation_errors']
            assert record.get('measurement_valid', True), record.get('measurement_invalidation')
            assert reporting.host_contended(record) is None
            assert record['paired_inputs'] == source_row['paired_inputs']
            assert all(len(record['metrics'][f'{mode}_edits_s']) == 60 for mode in ('bind', 'volume'))
            assert record['resources']['engine']['ncpu'] == 9
            assert len(record['resources']['phase_receipts']) == 126
            if name == 'ctrs':
                assert record['cpu_accounting'] == {'complete': True, 'nat_connections': 0}
            print(f'{pair} {name}: exact results for 60 edits on each mount', flush=True)
    competitor_running_after = len(orb.sh(['ps', '-q']).stdout.splitlines())
    (ctx.results_dir / 'image-admission.json').write_text(json.dumps({'images': images,
        'orbstack_running_containers_before': competitor_running_before,
        'orbstack_running_containers_after': competitor_running_after}, indent=2) + '\n')
finally:
    if ctrs.proc is not None:
        ctrs.proc.terminate()
        assert ctrs.proc.wait(timeout=30) == 0
