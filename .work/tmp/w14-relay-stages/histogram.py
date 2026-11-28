from collections import defaultdict
import json
import math
from pathlib import Path
import sys

records = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
groups = defaultdict(list)
expected = {"connection_and_header", "descriptor_setup", "thread_spawn", "worker_start"}
total_fallback = 0
for row in records:
    if row["variant"] != "candidate":
        continue
    stages = row["tcp"]["stages"]
    assert stages.keys() == expected
    fallback = row["tcp"]["published_relays"]["vsock"]
    total_fallback += fallback
    for name, bins in stages.items():
        assert len(bins) == 48 and min(bins) >= 0 and sum(bins) == fallback
        groups[name].append(bins)


def bucket(histogram, fraction):
    rank = math.ceil(sum(histogram) * fraction)
    seen = 0
    for bin, count in enumerate(histogram):
        seen += count
        if seen >= rank:
            return ((1 << bin) / 1000, (1 << (bin + 1)) / 1000)
    raise ValueError("empty observation histogram")


assert len(records) == 6
assert all(len(items) == 3 for items in groups.values())
for name, bins in sorted(groups.items()):
    combined = [sum(group) for group in zip(*bins, strict=True)]
    assert sum(combined) == total_fallback
    print(json.dumps({"name": name, "count": total_fallback, "p50_us": bucket(combined, .5),
                      "p95_us": bucket(combined, .95), "p99_us": bucket(combined, .99),
                      "p95_us_by_leg": [bucket(leg, .95) for leg in bins]}))
