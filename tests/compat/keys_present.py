"""Prints which of the named keys an inspect body read on stdin has, one per line.

Usage: keys_present.py OBJECT KEY...

OBJECT is `.` for the body itself or a top-level key such as `HostConfig`.
"""

import json
import sys

body = json.load(sys.stdin)
obj = body if sys.argv[1] == "." else body.get(sys.argv[1]) or {}
for key in sys.argv[2:]:
    if key in obj:
        print(key)
