"""Prints part of a JSON body read on stdin, keys kept in the order the engine wrote them.

Usage: json_get.py MODE [KEY...]

The KEYs walk into the body, a number indexing a list. MODE is `value` for
the value there, compact; `keys` for its keys, joined by commas; `has` for
`yes` or `no`, whether it is there at all.
"""

import json
import sys

MODES = ("value", "keys", "has")
if len(sys.argv) < 2 or sys.argv[1] not in MODES:
    raise SystemExit("usage: json_get.py value|keys|has [KEY...]")
mode, path = sys.argv[1], sys.argv[2:]
value = json.load(sys.stdin)
found = True
for key in path:
    if isinstance(value, list) and key.isdigit() and int(key) < len(value):
        value = value[int(key)]
    elif isinstance(value, dict) and key in value:
        value = value[key]
    else:
        found = False
        break
if mode == "has":
    print("yes" if found else "no")
elif not found:
    print("<absent>")
elif mode == "keys":
    print(",".join(value) if isinstance(value, dict) else "<not an object>")
else:
    print(json.dumps(value, separators=(",", ":")))
