import json
from pathlib import Path
import statistics
import sys

import reporting

root = Path(sys.argv[1])
rows, issues = reporting.load_records([root / 'trials.jsonl'])
report = reporting.analyze(rows, issues)
cohort, = report['cohorts']
assert not issues and not cohort['metadata_gaps'] and not cohort['rejections'], cohort
assert cohort['valid_pairs'] == cohort['attempted_pairs'] == 10 and len(rows) == 20
assert all(row['correctness']['ok'] and not row['validation_errors']
           and row['metrics']['correct'] == row['metrics']['results'] == 120
           and row['metrics']['missed'] == row['metrics']['stale'] == 0 for row in rows)
assert len({row['git_sha'] for row in rows}) == 1
assert len({row['provenance']['build_outputs']['ctrs_binary_sha256'] for row in rows}) == 1
print('Host load fallback', sum(reporting.foreign_cores(row) is None for row in rows))
for phase in ('setup', 'edits', 'cleanup'):
    samples = [r['resources']['phases'][phase].get('foreign_cpu_cores') for r in rows]
    values = [n for n in samples if n is not None]
    print(phase, len(values), max(values))
print('Max endpoint host load', max(load[0] for r in rows for load in r.get('host_load', {}).values() if isinstance(load, list)))
for side in ('ctrs', 'orbstack'):
    legs = [row for row in rows if row['engine'] == side]
    print(side, {key: statistics.median(row['metrics'][key] for row in legs)
                 for key in ('edit_to_result_p50_s', 'edit_to_result_p95_s')},
          'max NAT connections', max((row.get('cpu_accounting') or {}).get('nat_connections') or 0 for row in legs),
          'memory ceiling', {r['resources']['engine']['mem_total_bytes'] for r in legs})
for metric in cohort['metrics']:
    print(metric['metric'], metric['ratio_median'], metric['ci95'], metric['assessment'])
(root / 'watch-bind-report.json').write_text(json.dumps(report, indent=2) + '\n')
