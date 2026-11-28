from collections import Counter
from hashlib import md5
import json
from pathlib import Path
import sys

seed = Counter((f'item-{index}', md5(str(index).encode()).hexdigest())
               for index in range(1, 501))

for path in map(Path, sys.argv[1:]):
    totals = Counter()
    pair_receipts = {}
    rows = [json.loads(line) for line in path.read_text().splitlines()]
    assert len(rows) == 20
    assert {row['pair_id'] for row in rows} == set(range(1, 11))
    for row in rows:
        base = path.parent / 'trials' / row['trial_id'].removeprefix(row['run_id'] + '-')
        client = json.loads((base / 'load.json').read_text())
        writes = [json.loads(line) for line in (base / 'load.json.writes.jsonl').read_text().splitlines()]
        persisted = json.loads((base / 'persisted-items.json').read_text())
        acknowledged = Counter((write['name'], write['payload']) for write in writes)
        assert len(acknowledged) == len(writes) == client['writes_ok'] == row['metrics']['writes_ok']
        assert Counter(map(tuple, persisted)) == seed + acknowledged
        assert not (base / 'load.json.errors.jsonl').read_text().strip()
        assert client['requests_ok'] == row['metrics']['requests_ok']
        params = row['workload_params']
        assert params['operations'] == 50_000 and params['request_rate'] is None
        assert client['requests_ok'] == client['reads_ok'] + client['writes_ok'] == 50_000
        pair_id = row['pair_id']
        leg = (row['engine'], params['seed'], client['reads_ok'], acknowledged)
        if pair_id in pair_receipts:
            engine, other_seed, other_reads, other_writes = pair_receipts.pop(pair_id)
            assert engine != row['engine']
            assert (other_seed, other_reads, other_writes) == leg[1:]
        else:
            pair_receipts[pair_id] = leg
        totals[row['engine'], 'requests'] += client['requests_ok']
        totals[row['engine'], 'writes'] += len(writes)
    assert not pair_receipts
    print(path.parent.name, dict(totals))
