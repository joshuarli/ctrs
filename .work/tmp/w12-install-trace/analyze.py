from collections import Counter, defaultdict
import json
import math
from pathlib import Path
import re
import statistics
import sys

LINE = re.compile(r"^\s*(.*?)-(\d+)\s+\[(\d+)\]\s+\S+\s+(\d+\.\d+): (fuse_request_send|fuse_request_end): (.*)$")
START = re.compile(r"connection (\d+) req (\d+) opcode (\d+) \((\w+)\) len (\d+)$")
END = re.compile(r"connection (\d+) req (\d+) len (\d+) error (-?\d+)$")


def micros(stamp):
    seconds, decimal = stamp.split(".")
    return int(seconds) * 1_000_000 + int(decimal.ljust(6, "0"))


def summarize_intervals(intervals):
    starts = sorted(begin for begin, _ in intervals)
    ends = sorted(end for _, end in intervals)
    if not starts:
        return {"union_us": 0, "peak_pending": 0, "span_us": 0}
    current = 0
    peak = 0
    active = 0
    first = starts[0]
    last = first
    i = j = 0
    while i < len(starts) or j < len(ends):
        time = min(starts[i] if i < len(starts) else ends[-1],
                   ends[j] if j < len(ends) else starts[-1])
        if current:
            active += time - last
        while i < len(starts) and starts[i] == time:
            current += 1
            i += 1
        while j < len(ends) and ends[j] == time:
            current -= 1
            j += 1
        assert current >= 0
        peak = max(peak, current)
        last = time
    assert current == 0
    return {"union_us": active, "peak_pending": peak, "span_us": last - first}


def analyze(path):
    pending = {}
    intervals = defaultdict(list)
    by_command = defaultdict(list)
    result_sizes = Counter()
    requests = Counter()
    operrors = Counter()
    threads = Counter()
    with path.open() as trace:
        if trace.readline() != "LOST 0\n":
            raise ValueError("missing zero-loss tracefs receipt")
        for line in trace:
            fields = LINE.match(line)
            if fields is None:
                if ": fuse_request_send:" in line or ": fuse_request_end:" in line:
                    raise ValueError(f"could not decode trace line {line}")
                continue
            command, pid, _cpu, stamp, event, message = fields.groups()
            stamp_us = micros(stamp)
            if event == "fuse_request_send":
                connection, request, _number, opname, length = START.fullmatch(message.strip()).groups()
                key = connection, request
                if key in pending:
                    raise ValueError(f"duplicate request {key}")
                pending[key] = (stamp_us, opname, command)
                requests[opname] += int(length)
                threads[(connection, pid, command, opname)] += 1
            else:
                connection, request, length, error = END.fullmatch(message.strip()).groups()
                key = connection, request
                began_us, opname, origin = pending.pop(key)
                assert began_us <= stamp_us
                interval = began_us, stamp_us
                intervals[opname].append(interval)
                by_command[origin].append(interval)
                result_sizes[opname] += int(length)
                if error != "0":
                    operrors[opname, error] += 1
    if pending:
        raise ValueError(f"trace window ended with {len(pending)} incomplete requests")
    stats = {}
    for name, calls in intervals.items():
        elapsed = sorted(end - begin for begin, end in calls)
        stats[name] = {"calls": len(calls), "sum_us": sum(elapsed),
                       "median_us": statistics.median(elapsed),
                       "p95_us": elapsed[math.ceil(.95 * len(elapsed)) - 1],
                       "p99_us": elapsed[math.ceil(.99 * len(elapsed)) - 1],
                       "max_us": max(elapsed),
                       "request_bytes": requests[name], "response_bytes": result_sizes[name],
                       **summarize_intervals(calls)}
    all_intervals = [call for calls in intervals.values() for call in calls]
    return {"trace": str(path), "count": len(all_intervals), **summarize_intervals(all_intervals),

            "opcodes": dict(sorted(stats.items(), key=lambda value: -value[1]["sum_us"])),
            "commands": {name: {"count": len(calls), **summarize_intervals(calls)}
                         for name, calls in by_command.items()},
            "errors": {f"{name}:{error}": count for (name, error), count in operrors.items()},
            "thread_counts": [{"connection": c, "pid": int(t), "comm": n, "op": o, "count": count}
                              for (c, t, n, o), count in threads.most_common()]}


for arg in sys.argv[1:]:
    print(json.dumps(analyze(Path(arg))), flush=True)
