from pathlib import Path
import shutil

import diagnostic_signals
import runner


diagnostic_signals.install_cleanup_signals()
runner.CTRS_BIN = Path(__file__).resolve().with_name('ctrs')
run_one = runner.run_one


def guarded_trial(ctx, engine_name, case_id, state, **kwargs):
    free = shutil.disk_usage(runner.REPO).free
    if free < 16 * 1024**3:
        raise RuntimeError(f'W7 operating disk floor before {engine_name} pair {kwargs["pair_id"]}: {free} bytes free')
    rec = run_one(ctx, engine_name, case_id, state, **kwargs)
    if engine_name == 'ctrs' and rec.get('cpu_accounting') != {'complete': True, 'nat_connections': 0}:
        raise RuntimeError(f'W7 fallback route did not give a zero-NAT receipt in pair {kwargs["pair_id"]}')
    return rec


runner.run_one = guarded_trial
raise SystemExit(runner.main())
