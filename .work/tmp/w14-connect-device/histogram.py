from collections import defaultdict
import json
import math
from pathlib import Path
import sys

rows = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
assert len(rows) == 10
stage_names = {"queue", "device", "framework", "wakeup", "descriptor"}
groups = defaultdict(list)
totals = defaultdict(int)
for row in rows:
    assert row["variant"] in {"stock", "candidate"}
    measured = row["tcp"]["stages"]
    assert measured.keys() == stage_names
    connections = row["tcp"]["published_relays"]["vsock"]
    totals[row["variant"]] += connections
    for name, buckets in measured.items():
        assert len(buckets) == 48 and min(buckets) >= 0 and sum(buckets) == connections
        groups[row["variant"], name].append(buckets)


def percentile(counts, q):
    rank = math.ceil(sum(counts) * q)
    for i, count in enumerate(counts):
        rank -= count
        if rank <= 0:
            return [(1 << i) / 1000, (1 << (i + 1)) / 1000]
    raise ValueError("empty stage")


for (variant, stage), samples in sorted(groups.items()):
    assert len(samples) == 5
    all_counts = [sum(values) for values in zip(*samples, strict=True)]
    assert sum(all_counts) == totals[variant]
    print(json.dumps({
        "variant": variant, "stage": stage, "connections": totals[variant],
        "p50_us": percentile(all_counts, .5), "p95_us": percentile(all_counts, .95),
        "p99_us": percentile(all_counts, .99),
        "leg_p95_us": [percentile(counts, .95) for counts in samples],
    }))
