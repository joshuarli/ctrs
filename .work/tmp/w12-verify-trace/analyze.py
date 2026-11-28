from collections import Counter
import json
from pathlib import Path
import re
import sys

send = re.compile(r'\s*(\S+)-(\d+)\s+\[\d+\]\s+\S+\s+(\d+\.\d+): fuse_request_send: connection (\d+) req (\d+) opcode (\d+) \((\w+)\) len (\d+)')
end = re.compile(r'\s*(\S+)-(\d+)\s+\[\d+\]\s+\S+\s+(\d+\.\d+): fuse_request_end: connection (\d+) req (\d+) len (\d+) error (-?\d+)')
for path in map(Path, sys.argv[1:]):
    starts = {}
    counts = Counter()
    error_counts = Counter()
    total_wait = Counter()
    commands = set()
    first = last = None
    with path.open() as trace:
        assert trace.readline() == 'LOST 0\n'
        for line in trace:
            if row := send.match(line):
                command, pid, stamp, conn, request, _, op, _ = row.groups()
                key = conn, request
                assert key not in starts, row.groups()
                starts[key] = float(stamp), op
                counts[op] += 1
                commands.add((conn, command, pid))
                if first is None:
                    first = float(stamp)
            elif row := end.match(line):
                _, _, stamp, conn, request, _, errno = row.groups()
                key = conn, request
                assert key in starts, row.groups()
                start, op = starts.pop(key)
                last = float(stamp)
                assert start <= last
                total_wait[op] += last - start
                if errno != '0':
                    error_counts[op, errno] += 1
    assert not starts
    print(json.dumps({
        'path': path.name, 'client_ids': sorted(commands),
        'requests': sum(counts.values()), 'opcodes': dict(counts.most_common()),
        'span_s': last - first if first is not None else 0,
        'sum_wait_s': total_wait,
        'errors': {f'{op}:{errno}': count for (op, errno), count in error_counts.items()},
    }))
