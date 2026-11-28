from collections import defaultdict
import json
from pathlib import Path
from statistics import median
import sys

import reporting

for path in map(Path, sys.argv[1:]):
    rows, issues = reporting.load_records([path])
    assert not issues and rows
    report = reporting.analyze(rows, issues)
    cohort, = report['cohorts']
    pairs = defaultdict(list)
    for row in rows:
        pairs[row['pair_id']].append(row)
    stats = defaultdict(list)
    for pair, legs in pairs.items():
        sides = {row['engine']: row for row in legs}
        assert set(sides) == {'ctrs', 'orbstack'}, legs
        assert len(legs) == 2 and legs[0]['paired_inputs'] == legs[1]['paired_inputs']
        for engine, row in sides.items():
            params = row['workload_params']
            assert params['operations'] is None and params['duration'] == 20 and params['concurrency'] in (1, 4, 8, 16)
            assert params['resource_lane'] == 'installed-default' and params['request_rate'] is None
            assert row['resources']['engine']['ncpu'] == 9
            if engine == 'ctrs':
                required = {p['role']: p for p in row['running_identity']['required_processes']}
                assert required['daemon']['executable']['sha256'] == '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'
                assert sorted(x['sha256'] for x in required['vm']['boot_assets']) == [
                    '19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f',
                    'fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87',
                ]
            media = row['metrics']
            assert media['mode'] == 'saturation' and media['errors'] == 0
            assert media['requests_ok'] == media['reads_ok'] + media['writes_ok'] == media['requests'] > 0
            assert 20 <= media['wall_seconds'] < 21
            counts = row['correctness']['checks']['item_count']
            assert counts['expected'] == counts['got'] == 500 + media['writes_ok']
            assert row['correctness']['checks']['exact_persisted_items']
            assert row['correctness']['checks']['fixed_work_complete']
            assert reporting.host_contended(row) is None or cohort['rejections']
            resource = row['resources']['phases']['workload']
            assert not resource['errors'] and resource['cpu_seconds'] > 0
            stats[(engine, 'workload_cpu')].append(resource['cpu_seconds'])
            stats[(engine, 'outside_cores')].append(resource['foreign_cpu_cores'])
            stats[(engine, 'requests')].append(media['requests_ok'])
            stats[(engine, 'writes')].append(media['writes_ok'])
            stats[(engine, 'requests_per_second')].append(media['rps'])
            stats[(engine, 'nat_connections')].append(row.get('cpu_accounting', {}).get('nat_connections'))
    print(path.parent.name)
    for (engine, key), values in stats.items():
        known = [v for v in values if v is not None]
        print(engine, key, (min(known), median(known), max(known)) if known else 'unknown')
    print(reporting.render_markdown(report))
