from collections import Counter
from hashlib import md5
import json
from pathlib import Path
import sys

seed = Counter((f'item-{index}', md5(str(index).encode()).hexdigest())
               for index in range(1, 501))

for path in map(Path, sys.argv[1:]):
    totals = Counter()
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
        totals[row['engine'], 'requests'] += client['requests_ok']
        totals[row['engine'], 'writes'] += len(writes)
    print(path.parent.name, dict(totals))
