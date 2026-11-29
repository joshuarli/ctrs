"""Prints the fields an empty stats sample is judged by, one JSON line per sample on stdin."""

import json
import sys

FIELDS = ("name", "id", "read", "preread", "memory_stats", "pids_stats", "num_procs")

for line in sys.stdin:
    sample = json.loads(line)
    print(json.dumps({k: sample.get(k) for k in FIELDS}, separators=(",", ":")))
