from collections import Counter
from hashlib import md5, sha256
import json
from pathlib import Path
import sys

from mixed_resources import summarize


def load(folder, name):
    return json.loads((folder / name).read_text())


def backing(snapshot):
    file, = snapshot['files']
    assert snapshot['status'] == snapshot['exclusive_allocation_status'] == 'ok'
    return (file['device'], file['inode']), file['allocated_bytes'], file['exclusive_allocated_bytes']


result = Path(sys.argv[1])
assert load(result, 'driver-result.json') == {'status': 'passed', 'cleanup_errors': [], 'error': None}
trial = load(result, 'trials.jsonl')
assert trial['correctness']['ok'] and not trial['validation_errors']
cycles = trial['cycles']
growth = trial['resources']['cycle_growth']
observations = growth['observations']
assert len(cycles) == len(observations) >= 6 and growth['minimum_coverage_met']
owner = trial['running_identity']['required_processes']
assert [process['executable']['sha256'] for process in owner if process['role'] == 'daemon'] == [
    '74dad6a03b91dff789f8a209a476f5c427e161f45793097644c71eb2198d0116']
assert {asset['sha256'] for process in owner if process['role'] == 'vm' for asset in process['boot_assets']} == {
    '19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f',
    'c231a7d10244a1692009c4c7b88f1da73d1c43d6e8fdb6e8c2aafb82d3fe55b1'}
seed = Counter((f'item-{i}', md5(str(i).encode()).hexdigest()) for i in range(1, 501))
service = sentinel = identity = None
interventions = []
writes_total = 0

for i, (cycle, observation) in enumerate(zip(cycles, observations)):
    assert cycle['exact_state']
    folder = result / 'ctrs' / f'cycle-{i}'
    writes = load(folder, 'acknowledged-writes.json')
    exact_writes = Counter((write['name'], write['payload']) for write in writes)
    assert len(writes) == len(exact_writes)
    assert Counter(map(tuple, load(folder, 'persisted-items.json'))) == seed + exact_writes
    assert Counter(map(tuple, load(folder, 'explicitly-deleted-items.json'))) == exact_writes
    for filename in ('retained-items.json', 'trim-retained-items.json'):
        assert Counter(map(tuple, load(folder, filename))) == seed
    load_result = load(folder, 'load.json')
    assert load_result['reads_ok'] + load_result['writes_ok'] == 5000
    assert load_result['writes_ok'] == len(writes) and load_result['errors'] == 0
    writes_total += len(writes)
    queue = load(folder, 'queue.json')
    assert queue['correctness']['ok'] and queue['metrics']['jobs'] == 200 and queue['metrics']['artifacts'] == 400
    jobs = load(folder, 'build-jobs.json')
    assert len(jobs) == 16 and all(job['error'] is None and job['cleanup_error'] is None for job in jobs)
    phase_service = load(folder, 'service-lifecycle.json')
    service = service or phase_service
    assert service == phase_service
    mount = load(folder, 'discard-mount.json')
    assert mount['device'] == '/dev/vda' and 'discard' in mount['options'].split(',')
    trim = load(folder, 'trim-cycle.json')
    assert trim['cycle'] == i and trim['operation'] == 'trim'
    guest = trim['guest']
    sentinel = sentinel or guest['sentinel_sha256']
    assert sentinel == guest['sentinel_sha256']
    before_id, before_alloc, before_private = backing(trim['before'])
    after_id, after_alloc, after_private = backing(trim['after'])
    observed_id, observed_alloc, observed_private = backing(observation['allocation'])
    identity = identity or before_id
    assert identity == before_id == after_id == observed_id
    assert load(folder, 'resource-observation.json') == observation
    interventions.append({'cycle': i, 'ordinary_reclaimed': before_alloc - after_alloc,
                          'private_reclaimed': before_private - after_private,
                          'ordinary_observed': observed_alloc, 'private_observed': observed_private})

print('exact_cycles', len(cycles), 'acknowledged_writes', writes_total)
for samples in (observations[:6], observations):
    summary = summarize(growth['plan'], samples)
    print('observations', len(samples))
    for key in ('active_disk_allocation', 'physical_footprint', 'file_descriptors'):
        print(key, {name: summary[key][name] for name in ('growth_status', 'post_warmup_growth', 'return_status', 'final_return_difference')})
print('trim_samples', json.dumps(interventions, sort_keys=True))
print('trial_sha256', sha256((result / 'trials.jsonl').read_bytes()).hexdigest())
