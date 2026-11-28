from pathlib import Path
import secrets
import shutil

import diagnostic_signals
import runner


diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
work = Path(__file__).resolve().parent
inputs = {
    'stock': work / 'candidate-test-stock',
    'selective': work / 'selective-ctrs',
}
root = runner.WORK / 'engines/ctrs-cold-2-607b-97000'
assert (root / 'data/vm/data.img').is_file()
run = 'w1-mirror-cold-screen-' + secrets.token_hex(3)
runner.CTRS_BIN = inputs['stock']
ctx = runner.RunContext(run)
ctx.design = 'macos-mirror-startup-screen'
ctx.resource_lane = 'installed-default'
ctx.workload_params = {'cold': True, 'resource_lane': 'installed-default',
                       'fixture_version': runner.W1_FIXTURE_VERSION}
print(ctx.results_dir, flush=True)
pinned = None
for pair in range(1, 7):
    runner.wait_for_quiet_host(4, 120)
    order = ('stock', 'selective') if pair % 2 else ('selective', 'stock')
    for index, mode in enumerate(order):
        assert shutil.disk_usage(runner.REPO).free >= 16 * 1024**3, 'disk floor before next W1 leg'
        runner.CTRS_BIN = inputs[mode]
        ctx.provenance['build_outputs'] = {'ctrs_binary_sha256': runner.sha256_file(runner.CTRS_BIN),
                                           **runner.guest_provenance()}
        engine = runner.Engine('ctrs', run, fresh_dir=root, resource_lane='installed-default')
        assert not Path(engine.socket.removeprefix('unix://')).exists()
        try:
            trial = runner.trial_w1(ctx, engine, 'cold')
            trial.update(pair_id=pair, order_index=index, slot=mode, design=ctx.design)
            ctx.write(trial)
            assert trial['correctness']['ok'] and not trial['validation_errors'], trial['validation_errors']
            assert trial['correctness']['checks']['cold_pinned_images_preserved']
            assert trial['metrics']['cold_daemon_ready_s'] > 0 and trial['metrics']['cold_roundtrip_s'] > 0
            if pinned is None:
                pinned = trial['paired_inputs']
            assert trial['paired_inputs'] == pinned
            print(pair, mode, 'daemon=', trial['metrics']['cold_daemon_ready_s'],
                  'roundtrip=', trial['metrics']['cold_roundtrip_s'], flush=True)
        finally:
            engine.stop()
