from collections import Counter
import json
from pathlib import Path
from statistics import median

from fixtures.w14.lifecycle_tool import percentile
from reporting import bootstrap_ci

work = Path(__file__).resolve().parent
with (work / 'joined.jsonl').open() as report:
    rows = [json.loads(line) for line in report]
assert len(rows) == 13 and rows[0]['arm'] == 'warmup'
for row in rows:
    assert len(row['samples']) == 32
    assert {sample['client_id'] for sample in row['samples']} == set(range(32))
    row['classes'] = Counter(state['observed'] for sample in row['samples'] for state in sample['qos'].values())
    assert row['classes'] == {25 if row['arm'] == 'raised' else 21: 64}, row['classes']
    row['routes'] = Counter(sample['route'] for sample in row['samples'])
    row['p50_ms'] = percentile([sample['resume_ms'] for sample in row['samples']], 50)
    row['p99_ms'] = percentile([sample['resume_ms'] for sample in row['samples']], 99)
    print(json.dumps({key: value for key, value in row.items() if key != 'samples'}, sort_keys=True))

metrics = ('p50_ms', 'p99_ms', 'lifecycle_cpu_s')
ratios = {name: [] for name in metrics}
for pair in range(1, 7):
    legs = [row for row in rows if row['pair'] == pair]
    assert [row['arm'] for row in legs] == (['default', 'raised'] if pair % 2 else ['raised', 'default'])
    control, candidate = sorted(legs, key=lambda row: row['arm'])
    for metric in metrics:
        ratios[metric].append(candidate[metric] / control[metric])

for metric, values in ratios.items():
    limit = .95 if metric == 'p50_ms' else 1.03
    interval = bootstrap_ci(values)
    print(metric, 'pair_ratios', [round(v, 5) for v in values], 'median', median(values),
          'interval', interval, 'limit', limit, 'met', interval[1] <= limit)
