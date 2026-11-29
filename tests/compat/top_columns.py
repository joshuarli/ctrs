"""Prints a `GET /containers/ID/top` body read on stdin as the checks compare it.

Usage: top_columns.py titles | top_columns.py COLUMN...

`titles` prints the titles on one line; otherwise each process prints the named
columns joined by a space, one process per line in ps's order. An error body
prints its message.
"""

import json
import sys

body = json.load(sys.stdin)
if "message" in body:
    print(body["message"])
elif sys.argv[1:] == ["titles"]:
    print(" ".join(body["Titles"]))
else:
    at = [body["Titles"].index(c) for c in sys.argv[1:]]
    for process in body["Processes"] or []:
        print(" ".join(process[i] for i in at))
