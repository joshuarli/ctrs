import json
from pathlib import Path
import statistics
import sys

import reporting

root = Path(sys.argv[1])
rows, issues = reporting.load_records([root / 'trials.jsonl'])
report = reporting.analyze(rows, issues)
assert not issues and len(rows) == 20, (len(rows), issues)
cohort, = report['cohorts']
assert not cohort['metadata_gaps'], cohort['metadata_gaps']
for row in rows:
    assert row['git_sha'] == 'ce5055587f9b7f609925f65eb8eb6b42e26a26b8'
    params = row['workload_params']
    assert (params['fixture_version'], params['mode'], params['idle_seconds'], params['clients']) == (
        'w14-v4-buffered-frames', 'idle-resume', 30, 32)
    assert row['correctness']['ok'] and not row['validation_errors'], row['validation_errors']
    assert all(row['correctness']['checks'][check] for check in (
        'results_exact', 'no_leaked_sessions', 'owned_cleanup'))
    results = row['metrics']
    assert results['successes'] == results['expected_successes'] == 32
    assert results['leaked_sessions'] == 0 and not any(results['errors'].values())
    assert sorted(client['id'] for client in results['clients']) == list(range(32))
    assert all(client['resume'] == 'ok' and not client['errors'] and len(client['latencies_ms']) == 1
               for client in results['clients'])
    assert row['resources']['phases']['lifecycle']['operation_wall_seconds'] >= 30
(root / 'w14-idle-report.json').write_text(json.dumps(report, indent=2) + '\n')
print(cohort['valid_pairs'], cohort['attempted_pairs'], cohort['rejections'])
for engine in ('ctrs', 'orbstack'):
    subset = [row for row in rows if row['engine'] == engine]
    print(engine, 'max outside cores', max(reporting.foreign_cores(row) for row in subset),
          'NAT count', sum((row.get('cpu_accounting') or {}).get('nat_connections') or 0 for row in subset))
    for key in ('latency_p50_ms', 'latency_p95_ms', 'latency_p99_ms', 'cleanup_latency_ms'):
        print(key, statistics.median(row['metrics'][key] for row in subset))
for metric in cohort['metrics']:
    print(metric['metric'], metric['ratio_median'], metric['ci95'], metric['assessment'])
