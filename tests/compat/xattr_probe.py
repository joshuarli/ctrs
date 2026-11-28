"""Prints the file argv[1] names and its user.compat xattr."""

import os
import sys

with open(sys.argv[1], encoding="utf-8") as f:
    print(f.read().strip(), os.getxattr(sys.argv[1], "user.compat").decode())
