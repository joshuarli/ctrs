from pathlib import Path
import hashlib
import json
import statistics
import sys
import uuid

import reporting
import runner


LIMITS = {'recovery_s': .95, 'recovered_p99_ms': 1.03, 'engine_cpu_per_success': 1.03}


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n')


def verify_observed_binary(engine, expected):
    identity = engine.measurement_identity
    processes = {proc['role']: proc for proc in identity.get('required_processes', ())}
    if set(processes) != {'vm', 'daemon'} or processes['daemon']['executable']['sha256'] != expected['ctrs_binary_sha256']:
        raise ValueError('W10 running daemon differs from the selected release')
    boot = {Path(artifact['path']).name: artifact['sha256'] for artifact in processes['vm']['boot_assets']}
    if boot != {'Image': expected['guest_kernel_sha256'], 'initramfs.cpio': expected['guest_initramfs_sha256']}:
        raise ValueError('W10 VM boot assets differ from the shared release')


def run_pair(variants, pair_id):
    order = ('250', '50') if pair_id % 2 else ('50', '250')
    rows = {}
    runner.wait_for_quiet_host(4., 3600.)
    for index, ttl in enumerate(order):
        binary, ctx, engine = variants[ttl]
        runner.CTRS_BIN = binary
        try:
            engine.ensure_up()
            if engine.proc is None:
                raise RuntimeError('refusing to adopt a pre-existing W10 daemon')
            row = runner.run_one(ctx, 'ctrs', 'W10', 'warm', pair_id=pair_id,
                                 order_index=index, slot='a' if ttl == '250' else 'b',
                                 keep_warm=True, seed=7 + pair_id * 10,
                                 duration=20., concurrency=8, write_ratio=.3,
                                 kill_at=6., down_for=3., interrupt_service='api')
            rows[ttl] = row
            print(f'pair {pair_id} {ttl} ms {row["trial_id"]} '
                  f'correct={row["correctness"]["ok"]}', flush=True)
            if not row['correctness']['ok'] or row['validation_errors']:
                raise ValueError(row['validation_errors'])
            verify_observed_binary(engine, ctx.provenance['build_outputs'])
            if reason := reporting.host_contended(row):
                raise ValueError(f'W10 trial failed host admission: {reason}')
        finally:
            engine.stop()
    current, shorter = rows['250'], rows['50']
    if (not current.get('paired_inputs') or current['paired_inputs'] != shorter.get('paired_inputs') or
            current['workload_params'] != shorter['workload_params']):
        raise ValueError('W10 paired inputs or parameters differ')
    base_info, candidate_info = (row['resources']['engine'] for row in (current, shorter))
    keys = ('ncpu', 'mem_total_bytes')
    if any(base_info.get(key) != candidate_info.get(key) or not base_info.get(key) for key in keys):
        raise ValueError('W10 engine resource envelopes differ')
    if any(type(row['cpu_accounting'].get('nat_connections')) is not int for row in rows.values()):
        raise ValueError('W10 host NAT coverage is missing')
    ratios = {}
    for metric in LIMITS:
        if metric == 'engine_cpu_per_success':
            baseline_value, baseline_issue = reporting._recovery_cpu_per_success(current)
            candidate_value, candidate_issue = reporting._recovery_cpu_per_success(shorter)
            if baseline_issue or candidate_issue:
                raise ValueError(f'W10 CPU receipts invalid: {baseline_issue}, {candidate_issue}')
        else:
            baseline_value, candidate_value = (row['metrics'][metric] for row in (current, shorter))
        if not (baseline_value > 0 and candidate_value > 0):
            raise ValueError(f'W10 metric is not positive: {metric}')
        ratios[metric] = candidate_value / baseline_value
    return {'pair': pair_id, 'ratios': ratios, 'trial_ids': {ttl: row['trial_id'] for ttl, row in rows.items()},
            'host_nat_connections': {ttl: row['cpu_accounting']['nat_connections'] for ttl, row in rows.items()}}


def main(root, base, candidate, scratch, pairs):
    runner.WORK = scratch
    runner.RESULTS = root / '.work/native-perf/results'
    runner.HOLD = root / '.work/tmp/hold'
    runner.HOLDS = root / '.work/tmp/holds'
    runner.DOCKER = runner.find_docker()
    run = 'w10-refusal-250-vs-50-' + uuid.uuid4().hex[:10]
    source = root / '.work/native-perf/engines/ctrs-warm'
    variants = {}
    for ttl, release in (('250', base), ('50', candidate)):
        binary = runner.CTRS_BIN = release / 'target/release/ctrs'
        ctx = runner.RunContext(run + '-' + ttl)
        ctx.design = 'binary-comparison'
        ctx.resource_lane = 'installed-default'
        ctx.provenance['driver_sha256'] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
        owned = scratch / ttl
        runner.clone_warm_engine(owned, source=source)
        engine = runner.Engine('ctrs', ctx.run_id, fresh_dir=owned, resource_lane=ctx.resource_lane)
        ctx.engines['ctrs'] = engine
        variants[ttl] = binary, ctx, engine
    results = runner.RESULTS / run
    results.mkdir()
    write(results / 'plan.json', {'pairs': pairs, 'limits': LIMITS, 'engine_runs': {
        ttl: {'run_id': ctx.run_id, 'provenance': ctx.provenance} for ttl, (_, ctx, _) in variants.items()},
        'method': 'alternating cold daemon starts on cloned warm private stores',
        'cpu_scope': 'engine CPU per successful response; host kernel NAT CPU excluded'})
    print('results:', results)
    paired = []
    for pair_id in range(1, pairs + 1):
        paired.append(run_pair(variants, pair_id))
        write(results / 'pairs.json', paired)
    summary = {'pairs': pairs, 'pilot': pairs == 1, 'criteria_met': None, 'metrics': {}}
    for metric, limit in LIMITS.items():
        ratios = [pair['ratios'][metric] for pair in paired]
        interval = reporting.bootstrap_ci(ratios) if pairs >= 2 else None
        summary['metrics'][metric] = {'ratio_median': statistics.median(ratios),
                                      'ci95': interval, 'upper_limit': limit,
                                      'screen_met': interval[1] <= limit if interval else None}
    if pairs == 10:
        summary['criteria_met'] = all(metric['screen_met'] for metric in summary['metrics'].values())
    write(results / 'summary.json', summary)
    print(json.dumps(summary, indent=2))
    return 0 if summary['criteria_met'] is not False else 1


if __name__ == '__main__':
    raise SystemExit(main(*map(Path, sys.argv[1:5]), int(sys.argv[5])))
