from collections import Counter
from itertools import groupby
import json
from pathlib import Path
import runpy
import sys


paths = sys.argv[1:]
sys.argv = [sys.argv[0]]
parser = runpy.run_path(str(Path(__file__).with_name("analyze.py")))
labels = ("miss", "init_lookup", "other_lookup", "other_op")


def analyze(path):
    pending = {}
    boundaries = []
    counts = Counter()
    durations = Counter()
    with open(path) as trace:
        assert trace.readline() == "LOST 0\n"
        for line in trace:
            fields = parser["LINE"].match(line)
            if fields is None:
                assert ": fuse_request_send:" not in line and ": fuse_request_end:" not in line
                continue
            task, _pid, _cpu, stamp, event, message = fields.groups()
            tick = parser["micros"](stamp)
            if event == "fuse_request_send":
                conn, req, _number, opcode, _length = parser["START"].fullmatch(message.strip()).groups()
                assert (conn, req) not in pending
                pending[conn, req] = (tick, task, opcode)
                continue
            conn, req, _length, error = parser["END"].fullmatch(message.strip()).groups()
            start, origin, opcode = pending.pop((conn, req))
            assert tick >= start
            if opcode != "FUSE_LOOKUP":
                group = 3
            elif error == "-2":
                group = 0
            elif origin == "init":
                group = 1
            else:
                group = 2
            counts[labels[group]] += 1
            durations[labels[group]] += tick - start
            if start != tick:
                boundaries.append((start, group, 1))
                boundaries.append((tick, group, -1))

    assert not pending and boundaries
    masks = Counter()
    active = [0] * len(labels)
    last = min(boundaries)[0]
    for time, changes in groupby(sorted(boundaries), key=lambda change: change[0]):
        mask = sum(1 << index for index, count in enumerate(active) if count)
        masks[mask] += time - last
        for _, group, delta in changes:
            active[group] += delta
        assert min(active) >= 0
        last = time
    assert not any(active)
    return {
        "trace": path,
        "counts": counts,
        "duration_sum_us": durations,
        "union_us": sum(time for mask, time in masks.items() if mask),
        "miss_any_us": sum(time for mask, time in masks.items() if mask & 1),
        "miss_only_us": masks[1],
        "init_lookup_only_us": masks[2],
        "other_lookup_only_us": masks[4],
        "lookup_without_other_ops_us": sum(masks[mask] for mask in range(1, 8)),
        "no_outstanding_us": masks[0],
        "span_us": sum(masks.values()),
    }


for path in paths:
    print(json.dumps(analyze(path)), flush=True)
