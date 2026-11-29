"""Prints whether an image's Identity names a repository it was pulled from, as a JSON list.

Usage: pull_identity.py REPOSITORY

Reads an image inspect body, or an image list made with manifests=1 (its
first row), on stdin. Prints one entry for the inspect body, or one per
image manifest whose content is there: true or false, whether REPOSITORY is
among its Identity's Pull repositories, or null with no Identity at all.
"""

import json
import sys

if len(sys.argv) != 2:
    raise SystemExit("usage: pull_identity.py REPOSITORY")
repository = sys.argv[1]
body = json.load(sys.stdin)
if isinstance(body, list):
    identities = [m.get("ImageData", {}).get("Identity") for m in body[0]["Manifests"] if m["Kind"] == "image" and m["Available"]]
else:
    identities = [body.get("Identity")]
print(json.dumps([None if i is None else repository in [p["Repository"] for p in i.get("Pull", [])] for i in identities]))
