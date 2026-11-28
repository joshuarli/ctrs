from pathlib import Path
import json
import sys
import uuid

import reporting
import runner
import workspace

root, release, scratch = map(Path, sys.argv[1:])
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.CTRS_BIN = release / 'target/release/ctrs'
workspace.INPUTS = root / '.work/tmp'
runner.DOCKER = runner.find_docker()
ctx = runner.RunContext('w12-watch-setup-' + uuid.uuid4().hex[:10])
ctx.resource_lane = 'installed-default'
ctx.design = 'watch-setup-diagnostic'
ctx.workload_params = {'cold': False, 'mount': 'bind', 'edits': 60,
                       'resource_lane': ctx.resource_lane}
print('results:', ctx.results_dir)
for pair_id, order in enumerate((('ctrs', 'orbstack'), ('orbstack', 'ctrs')), 1):
    proofs = []
    for order_index, name in enumerate(order):
        ctx.workload_id = runner.workload_id(ctx.run_id, 'W12-watch', pair_id, 0)
        engine = runner.Engine(name, ctx.run_id, resource_lane=ctx.resource_lane)
        try:
            engine.ensure_up()
            if name == 'ctrs' and engine.proc is None:
                raise RuntimeError('refusing to adopt an existing daemon')
            rec = workspace.trial_w12_watch(ctx, engine, 'warm', setup_breakdown=True)
            rec.update(pair_id=pair_id, order_index=order_index,
                       engine_server_version=runner.safe_version(engine))
            ctx.write(rec)
        finally:
            engine.stop()
        proof = reporting._w12_watch_receipt(rec, 'bind', 60)
        proofs.append(proof)
        setup = rec['resources']['setup_phases']
        print(json.dumps({'pair': pair_id, 'engine': name, 'exact_outputs': rec['metrics'].get('correct'),
                          'errors': rec['validation_errors'],
                          'setup_phases': {key: {metric: value.get(metric)
                                               for metric in ('operation_wall_seconds', 'cpu_seconds')}
                                           for key, value in setup.items()}}))
        if not rec['correctness']['ok'] or proof is None or len(setup) != 5:
            raise RuntimeError('W12 watch setup diagnostic failed its workload or phase checks')
        if any(phase.get('cpu_seconds') is None for phase in setup.values()):
            raise RuntimeError('W12 watch setup diagnostic lacks a CPU boundary')
    if proofs[0] != proofs[1]:
        raise RuntimeError('W12 watch proof inputs or verified outputs differ across engines')
