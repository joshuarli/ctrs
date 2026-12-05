"""Copies a sparse file, writing only the regions that hold data.

tests/data-disk.sh copies the 1 TiB data disk template onto a small volume
with it; a plain copy would write every hole as zeros.
Usage: python3 -I tests/lib/sparse_copy.py SOURCE DEST (DEST must not exist).
"""

import errno
import os
import sys


def main(source: str, dest: str) -> None:
    with open(source, "rb") as src_file, open(dest, "xb") as dst_file:
        src, dst = src_file.fileno(), dst_file.fileno()
        size = os.fstat(src).st_size
        os.ftruncate(dst, size)
        pos = 0
        while pos < size:
            try:
                data = os.lseek(src, pos, os.SEEK_DATA)
            except OSError as e:
                if e.errno != errno.ENXIO:
                    raise
                break
            pos = os.lseek(src, data, os.SEEK_HOLE)
            while data < pos:
                chunk = os.pread(src, min(1 << 20, pos - data), data)
                if not chunk:
                    sys.exit(f"{source} ended at {data} bytes while being copied")
                data += os.pwrite(dst, chunk, data)
        os.fsync(dst)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: sparse_copy.py SOURCE DEST")
    main(sys.argv[1], sys.argv[2])
