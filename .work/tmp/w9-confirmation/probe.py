import json
from pathlib import Path
import secrets
import threading

import diagnostic_signals
import registry_portfolio
import reporting
import runner


diagnostic_signals.install_cleanup_signals()
work = Path(__file__).resolve().parent
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = work / 'ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == 'd59eff1a7f5576a7d49e6e5edf0d5d64740fdc0f49c8e4729ce344d08c534796'
root = runner.REPO / '.work/tmp/w11-combined-reclaim/engine'
assert (root / 'data/vm/data.img').is_file()
portfolio_pin = json.loads((runner.FIXTURES / 'w8-v6/portfolio.json').read_text())
marked = portfolio_pin['images']['np-v6/marked']
image_ref = f"127.0.0.1:49419/np-v6/marked@{marked['manifest']}"
original = 'base-20261122T101434-f89b'
source_row = json.loads((runner.RESULTS / original / 'trials.jsonl').read_text().splitlines()[0])
assert source_row['workload_params']['image_ref'] == image_ref
run_id = 'w9-confirmation-' + secrets.token_hex(4)
ctx = runner.RunContext(run_id)
ctx.resource_lane = 'installed-default'
assert ctx.provenance['build_outputs'] == source_row['provenance']['build_outputs'], ctx.provenance
ctrs = runner.Engine('ctrs', run_id, fresh_dir=root, resource_lane='installed-default')
orb = runner.Engine('orbstack', run_id, resource_lane='installed-default')
ctx.engines.update(ctrs=ctrs, orbstack=orb)
print(ctx.results_dir, flush=True)


def verify_image(engine):
    image, = json.loads(engine.sh(['image', 'inspect', image_ref]).stdout)
    assert image['Os'] == 'linux' and image['Architecture'] == 'arm64'
    assert image['Id'] == marked['config' if engine.name == 'ctrs' else 'manifest']
    assert image['RootFS']['Layers'] == marked['diff_ids'] and image_ref in image['RepoDigests']
    return image


try:
    ctrs.ensure_up()
    assert ctrs.proc is not None and ctrs.proc.poll() is None
    assert not ctrs.sh(['ps', '-aq']).stdout.strip()
    competitor_running_before = len(orb.sh(['ps', '-q']).stdout.splitlines())
    if ctrs.sh(['image', 'inspect', image_ref], check=False).returncode:
        portfolio = registry_portfolio.prepare_pinned_portfolio(runner.WORK / 'inputs/w8-portfolio-v6/layout', portfolio_pin)
        with registry_portfolio.serve(portfolio, 49419) as server:
            registry = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': 0.05})
            registry.start()
            try:
                ctrs.sh(['pull', image_ref], timeout=180)
            finally:
                server.shutdown()
                registry.join(timeout=15)
                assert not registry.is_alive()
    images = {name: verify_image(engine) for name, engine in ctx.engines.items()}
    print('both pinned images verified, starting pairs', flush=True)
    for pair in range(1, 11):
        runner.wait_for_quiet_host(4.0, 180.0)
        order = ('ctrs', 'orbstack') if pair % 2 else ('orbstack', 'ctrs')
        for index, name in enumerate(order):
            record = runner.run_one(ctx, name, 'W9', 'warm', keep_warm=True, pair_id=pair,
                                    order_index=index, slot='a' if name == 'ctrs' else 'b', image_ref=image_ref)
            assert record['correctness']['ok'] and not record['validation_errors'], record['validation_errors']
            assert reporting.host_contended(record) is None
            assert all(record['metrics'][f'jobs_at_{workers}'] == 16 for workers in (1, 4, 8, 16))
            assert record['resources']['engine']['ncpu'] == 9
            assert len(record['resources']['phase_receipts']) == 4 and not record['resources'].get('phase_receipt_error')
            if name == 'ctrs':
                assert record['cpu_accounting'] == {'complete': True, 'nat_connections': 0}
            print(f'{pair} {name}: 64 exact jobs', flush=True)
    competitor_running_after = len(orb.sh(['ps', '-q']).stdout.splitlines())
    (ctx.results_dir / 'image-admission.json').write_text(json.dumps({'images': images,
        'orbstack_running_containers_before': competitor_running_before,
        'orbstack_running_containers_after': competitor_running_after}, indent=2) + '\n')
finally:
    if ctrs.proc is not None:
        ctrs.proc.terminate()
        assert ctrs.proc.wait(timeout=30) == 0
