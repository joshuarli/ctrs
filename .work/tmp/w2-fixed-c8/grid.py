from collections import Counter
import json
from pathlib import Path
import sys

import reporting

expected_ctrs = {
    'daemon': '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17',
    'vm': 'a5a0b635d42f86ffa9d2acab832e402a2b49ec4986144d426ddfcd74a20795e8',
}
expected_orbstack = {
    'daemon': '9898a51367c3097131ff2aec51242c7386827b0a1074014605340b354cc39b1e',
    'application': '48e096f309541c42ff9aa029dd1afae06bcae2875aa4a6c1ca273f79d44d9738',
}
boot_sha = [
    '19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f',
    'fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87',
]
cells = {}
pins = set()
complete = sys.argv[1] == '--complete'
paths = [Path(path) for path in sys.argv[1 + int(complete):]]
sums = Counter()
for path in paths:
    rows, issues = reporting.load_records([path])
    assert not issues and len(rows) == 20, (path, issues)
    report = reporting.analyze(rows, issues)
    cohort, = report['cohorts']
    assert cohort['valid_pairs'] == cohort['attempted_pairs'] == 10, cohort
    kinds = set()
    legs = Counter()
    for row in rows:
        engine = row['engine']
        params = row['workload_params']
        kinds.add((params['concurrency'], params['client_location']))
        pins.add(json.dumps(row['paired_inputs'], sort_keys=True))
        assert params['operations'] == 50_000 and params['request_rate'] is None
        assert params['resource_lane'] == 'installed-default' and not params['cold']
        assert row['resources']['engine']['ncpu'] == 9
        assert row['correctness']['ok'] and row['correctness']['checks']['exact_persisted_items']
        assert row['metrics']['requests_ok'] == 50_000 and row['metrics']['errors'] == 0
        required = {p['role']: p for p in row['running_identity']['required_processes']}
        identities = {role: p['executable']['sha256'] for role, p in required.items()}
        if engine == 'ctrs':
            assert identities == expected_ctrs, identities
            assert sorted(asset['sha256'] for asset in required['vm']['boot_assets']) == boot_sha
        else:
            assert engine == 'orbstack' and identities == expected_orbstack, identities
        legs[engine] += 1
        sums['requests'] += row['metrics']['requests_ok']
        sums['writes'] += row['metrics']['writes_ok']
    assert legs == {'ctrs': 10, 'orbstack': 10}, legs
    cell, = kinds
    assert cell not in cells
    cells[cell] = path.parent.name
assert len(pins) == 1, pins
if complete:
    assert set(cells) == {(clients, path) for clients in (1, 4, 8, 16) for path in ('guest', 'host')}
print('verified cells', list(sorted(cells.items())))
print('common inputs', pins.pop())
print('verified successful work', dict(sums))
