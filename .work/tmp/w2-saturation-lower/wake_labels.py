from collections import Counter
import json
from pathlib import Path
import sys

from diagnostics.w2_wake_trace import FIELD, LINE

root = Path(sys.argv[1])
for engine in ('ctrs', 'orbstack'):
    with (root / f'{engine}-wake.json').open() as stream:
        receipt = json.load(stream)
    assert receipt['trial_correct'] and receipt['trace']['lost_events'] == 0
    expected = receipt['trace']['wakes']
    result = Counter()
    running = {}
    lost = None
    with (root / f'{engine}-trace.txt').open() as trace:
        for line in trace:
            if line.startswith('LOST '):
                lost = int(line.split()[1])
            if ': sched_switch:' not in line and ': sched_waking:' not in line:
                continue
            match = LINE.match(line)
            assert match, line
            data = dict(FIELD.findall(match['body']))
            cpu = int(match['cpu'])
            if match['event'] == 'sched_switch':
                running[cpu] = int(data['next_pid'])
                continue
            target = int(data['target_cpu'])
            place = ('same-cpu' if target == cpu else 'remote-unknown' if target not in running
                     else 'remote-idle' if running[target] == 0 else 'remote-busy')
            result[match['comm'].strip(), data['comm'], place] += 1
    assert lost == 0
    total = Counter()
    for (_, _, place), count in result.items():
        total[place] += count
    assert dict(total) == expected
    remote_idle = {f'{waker}->{wakee}': count
                   for (waker, wakee, place), count in result.most_common()
                   if place == 'remote-idle'}
    print(json.dumps({'engine': engine, 'all_wakes': dict(total),
                      'top_remote_idle_labels': list(remote_idle.items())[:6],
                      'uvicorn_to_uvicorn': {place: result['uvicorn', 'uvicorn', place]
                                             for place in total},
                      'window_seconds': receipt['trace']['window_seconds'],
                      'rps': receipt['rps']}))
