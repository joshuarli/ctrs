import json
import os
from pathlib import Path
import secrets
import shutil

import diagnostic_signals
import runner

diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = Path(__file__).resolve().with_name('ctrs')
binary_hash = runner.sha256_file(runner.CTRS_BIN)
run_id = 'w7-vsock-build-' + secrets.token_hex(3)
ctx = runner.RunContext(run_id)
ctx.resource_lane = 'installed-default'
ctx.design = 'noise-control'
store = runner.WORK / 'engines' / 'ctrs-warm'
assert (store / 'data/vm/data.img').is_file()
assert 'CTRS_W7_DIAG_VSOCK' not in os.environ
print(ctx.results_dir, flush=True)

for index, path in enumerate(('nat', 'vsock', 'vsock', 'nat', 'nat', 'vsock'), 1):
    if shutil.disk_usage(runner.REPO).free < 16 * 1024**3:
        raise RuntimeError('W7 operating disk floor')
    ctx.workload_id = f'{runner.W7_OFFLINE_VERSION}:{run_id}:{index}'
    overrides = {'CTRS_W7_DIAG_VSOCK': '1'} if path == 'vsock' else {}
    engine = runner.Engine('ctrs', run_id, fresh_dir=store, resource_lane='installed-default', config_overrides=overrides)
    try:
        engine.ensure_up()
        assert engine.proc is not None and engine.proc.poll() is None
        runner.wake_vm(engine)
        before = runner.relay_counts(engine)
        info = runner.safe_engine_info(engine, memory_candidate=True)
        assert (info['ncpu'], info['vm_memory_ceiling_bytes'], info['vm_oom_kills']) == (9, 8192 << 20, 0)
        rec = runner.trial_w7(ctx, engine, f'{index}-{path}', fixture_version=runner.W7_OFFLINE_VERSION)
        rec['relay_delta'] = {group: runner.relay_delta(before, runner.relay_counts(engine), group) for group in ('host_bound', 'published')}
        rec['cpu_accounting'] = runner.cpu_accounting(before, runner.relay_counts(engine))
        rec['guest'] = runner.safe_engine_info(engine, memory_candidate=True)
        with ctx.jsonl.open('a') as file:
            file.write(json.dumps(rec, sort_keys=True) + '\n')
        receipt = next(ctx.results_dir.glob(f'trials/*-{index}-{path}/runtime-receipts.json'), None)
        receipt_hash = runner.sha256_file(receipt) if receipt else None
        print(f'{index} {path} ok={rec["correctness"]["ok"]} checks={len(rec["correctness"]["checks"])} relays={rec["relay_delta"]} receipt={receipt_hash}', flush=True)
        if not rec['correctness']['ok']:
            print(rec['validation_errors'], flush=True)
            raise ValueError('W7 correctness failure')
        assert rec['guest']['vm_oom_kills'] == 0
        assert receipt_hash == '0c7da05f53ededa3eafc9e993ce5e5434ad59b08a92668f5479e55d56057c587'
        assert rec['relay_delta']['host_bound'][path] > 0
        if path == 'vsock':
            assert rec['cpu_accounting'] == {'complete': True, 'nat_connections': 0}
    finally:
        if engine.proc is not None:
            engine.proc.terminate()
            assert engine.proc.wait(timeout=30) == 0
