from collections import Counter, defaultdict
import gzip
import json
import math
import re
import statistics
import sys


LINE = re.compile(r"^\s*(.*?)-(\d+)\s+\[(\d+)\]\s+\S+\s+(\d+)\.(\d+): (\w+): (.*)$")
STAGES = ("send", "enqueue", "submit", "retrieve", "finish", "end")
WORK = re.compile(r"work struct[= ]([0-9a-f]+)")


def analyze(path):
    send_by_tid = {}
    finish_by_tid = {}
    requests = {}
    active = {}
    counts = Counter()
    queues = defaultdict(Counter)
    submit_cpus = defaultdict(set)
    samples = defaultdict(list)
    worker_pending = {}
    workers = {}
    worker_intervals = []
    worker_delays = defaultdict(list)
    source = gzip.open if path.endswith(".gz") else open
    with source(path, "rt") as stream:
        assert stream.readline() == "LOST 0\n"
        for line in stream:
            match = LINE.match(line)
            if not match:
                continue
            _, tid, cpu, seconds, micros, event, body = match.groups()
            tick = int(seconds) * 1_000_000 + int(micros.ljust(6, "0"))
            if event.startswith("fuse_request_"):
                fields = body.split()
                key = (fields[1], fields[3])
                if event == "fuse_request_send":
                    assert key not in requests and tid not in send_by_tid, (key, tid)
                    send_by_tid[tid] = key
                    requests[key] = {"send": tick, "opcode": fields[6][1:-1]}
                elif event == "fuse_request_end":
                    record = requests.pop(key)
                    assert record is finish_by_tid.pop(tid), (key, tid)
                    record["end"] = tick
                    values = [record[name] for name in STAGES]
                    assert values == sorted(values), (key, values)
                    opcode = record["opcode"]
                    counts[opcode] += 1
                    queues[opcode][record["queue"]] += 1
                    submit_cpus[opcode].add(record["submit_cpu"])
                    samples[opcode].append([b - a for a, b in zip(values, values[1:])] + [values[-1] - values[0]])
            elif event.startswith("workqueue_"):
                work = WORK.match(body)[1]
                if event == "workqueue_queue_work":
                    assert work not in worker_pending
                    worker_pending[work] = tick
                elif event == "workqueue_execute_start":
                    assert tid not in workers
                    scheduled = worker_pending.pop(work, None)
                    assert scheduled is None or scheduled <= tick
                    workers[tid] = (work, scheduled, tick)
                    if scheduled is not None:
                        worker_intervals.append((scheduled, tick))
                elif event == "workqueue_execute_end":
                    assert workers.pop(tid)[0] == work
            elif event in STAGES:
                ptr = body.rsplit("req=", 1)[1].strip()
                if event == "enqueue":
                    if tid in send_by_tid:
                        assert ptr not in active, ptr
                        active[ptr] = requests[send_by_tid.pop(tid)]
                        active[ptr]["enqueue"] = tick
                    elif ptr in active:
                        counts["retry"] += 1
                elif event == "submit" and ptr in active:
                    active[ptr]["submit"] = tick
                    active[ptr]["queue"] = body.split("queue=")[1].split()[0]
                    active[ptr]["submit_cpu"] = int(cpu)
                elif event == "retrieve" and ptr in active and body.startswith("(virtio_fs_requests_done_work+"):
                    record = active[ptr]
                    assert "retrieve" not in record
                    record["retrieve"] = tick
                    if tid in workers:
                        _, scheduled, started = workers[tid]
                        assert started <= tick
                        if scheduled is not None:
                            submit = record["submit"]
                            delay = max(0, started - max(submit, scheduled))
                            worker_delays[record["opcode"]].append((delay, started - scheduled,
                                                                   tick - max(started, submit),
                                                                   scheduled < submit, started < submit))
                elif event == "finish" and ptr in active:
                    assert tid not in finish_by_tid, tid
                    finish_by_tid[tid] = active.pop(ptr)
                    finish_by_tid[tid]["finish"] = tick

    assert not send_by_tid and not finish_by_tid
    assert len(active) == len(requests)
    assert counts["FUSE_WRITE"] and counts["FUSE_CREATE"]

    def summarize(values):
        ordered = sorted(values)
        return [statistics.median(ordered), ordered[math.ceil(.95 * len(ordered)) - 1]]

    intervals = [f"{a}_to_{b}" for a, b in zip(STAGES, STAGES[1:])] + ["send_to_end"]
    union_us = 0
    previous_end = 0
    for scheduled, started in sorted(worker_intervals):
        union_us += max(0, started - max(scheduled, previous_end))
        previous_end = max(started, previous_end)
    return {
        "counts": counts,
        "requests_pending_at_end": len(requests),
        "queue_request_counts": {name: sorted(rows.values()) for name, rows in queues.items()},
        "submit_cpu_ids": {name: sorted(ids) for name, ids in submit_cpus.items()},
        "median_p95_us": {name: dict(zip(intervals, map(summarize, zip(*rows))))
                          for name, rows in samples.items()},
        "completion_workers": {
            "jobs_started": len(worker_intervals),
            "queued_to_start_median_p95_us": summarize([b - a for a, b in worker_intervals]) if worker_intervals else None,
            "queued_to_start_union_us": union_us,
            "jobs_pending_at_end": len(worker_pending),
            "jobs_running_at_end": len(workers),
            "request_intervals": {
                name: {
                    "samples": len(rows),
                    "dispatch_wait_after_submit_median_p95_us": summarize([row[0] for row in rows]),
                    "worker_wait_median_p95_us": summarize([row[1] for row in rows]),
                    "worker_started_to_retrieval_after_submit_median_p95_us": summarize([row[2] for row in rows]),
                    "queued_before_submit": sum(row[3] for row in rows),
                    "started_before_submit": sum(row[4] for row in rows),
                } for name, rows in worker_delays.items()},
        },
    }


for path in sys.argv[1:]:
    print(json.dumps(analyze(path)), flush=True)
