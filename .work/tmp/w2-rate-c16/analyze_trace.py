from collections import Counter
import json
from pathlib import Path
import sys

from diagnostics.w2_wake_trace import FIELD, LINE


def ns(value):
    seconds, fraction = value.split('.')
    return int(seconds) * 10**9 + int(fraction.ljust(9, '0'))


for path in map(Path, sys.argv[1:]):
    seen = Counter()
    clock_by_timer = {}
    by_worker = {}
    late = []
    lost = None
    for line in path.read_text().splitlines():
        if line.startswith('LOST '):
            lost = int(line.split()[1])
        match = LINE.match(line)
        if not match:
            continue
        event = match['event']
        fields = dict(FIELD.findall(match['body']))
        now = ns(match['ts'])
        if event == 'hrtimer_start' and match['comm'] == 'w2-clock':
            if not fields['function'].startswith('hrtimer_wakeup'):
                continue
            clock_by_timer[fields['hrtimer']] = int(match['pid']), int(fields['softexpires'])
            seen['timer_armed'] += 1
        elif event == 'hrtimer_expire_entry':
            token = fields['hrtimer']
            if token not in clock_by_timer:
                continue
            pid, due = clock_by_timer.pop(token)
            by_worker[pid] = {'pid': pid, 'due_ns': due, 'expire_ns': now,
                              'kernel_now_ns': int(fields['now'])}
            seen['timer_fired'] += 1
        elif event == 'sched_waking':
            pid = int(fields['pid'])
            if fields.get('comm') == 'w2-clock' and pid in by_worker:
                by_worker[pid]['waking_ns'] = now
                seen['worker_waking'] += 1
        elif event == 'sched_switch':
            pid = int(fields['next_pid'])
            if fields.get('next_comm') == 'w2-clock' and pid in by_worker and 'waking_ns' in by_worker[pid]:
                row = by_worker.pop(pid)
                seen['resumed'] += 1
                row['run_ns'] = now
                assert row['expire_ns'] <= row['waking_ns'] <= row['run_ns'], row
                if now > row['due_ns'] + 10**7:
                    late.append(row)
    assert lost == 0, (path, lost)
    summary = {'path': path.name, 'loss': lost, 'counts': dict(seen),
               'late': len(late),
               'already_late_at_expiration': sum(x['expire_ns'] > x['due_ns'] + 10**7 for x in late),
               'already_late_at_waking': sum(x['waking_ns'] > x['due_ns'] + 10**7 for x in late),
               'largest_expiration_lag_ms': max(((x['expire_ns'] - x['due_ns']) / 10**6 for x in late), default=None),
               'largest_wake_to_run_ms': max(((x['run_ns'] - x['waking_ns']) / 10**6 for x in late), default=None)}
    print(json.dumps(summary))
