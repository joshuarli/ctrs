"""Prints a file's permission bits in octal, as `stat -c %a` does on Linux."""

import os
import sys

print(format(os.stat(sys.argv[1]).st_mode & 0o7777, "o"))
