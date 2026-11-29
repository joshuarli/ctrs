"""Prints how many bytes stdin holds and their SHA-256: `N HEX`."""

import hashlib
import sys

digest = hashlib.sha256()
size = 0
for chunk in iter(lambda: sys.stdin.buffer.read(1 << 20), b""):
    size += len(chunk)
    digest.update(chunk)
print(size, digest.hexdigest())
