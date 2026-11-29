"""Writes a build context tar of the named files in a directory, without
the extended attributes macOS's tar adds, which Docker's classic builder
fails to apply.

    context_tar.py OUT DIR NAME...
"""

import sys
import tarfile

out, directory, names = sys.argv[1], sys.argv[2], sys.argv[3:]
with tarfile.open(out, "w", format=tarfile.USTAR_FORMAT) as tar:
    for name in names:
        tar.add(f"{directory}/{name}", name)
