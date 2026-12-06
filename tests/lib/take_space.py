"""Takes a volume's free space at once, as another Mac program could.

tests/data-disk.sh fills the disposable volume that holds the data disk with
it faster than the guest samples the volume's free space. F_PREALLOCATE, a
macOS fcntl, allocates without writing, so the whole space goes in well
under a second.
Usage: python3 -I tests/lib/take_space.py FILE LEAVE_MIB (FILE must not exist).
"""

import errno
import fcntl
import os
import struct
import sys

F_PREALLOCATE = 42
F_ALLOCATEALL = 4
F_PEOFPOSMODE = 3
FSTORE = "=Iiqqq"


def take(path: str, leave: int) -> int:
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        taken = 0
        chunk = 256 << 20
        while chunk >= 1 << 20:
            st = os.statvfs(os.path.dirname(path))
            if st.f_bavail * st.f_frsize - chunk < leave:
                chunk >>= 1
                continue
            request = struct.pack(FSTORE, F_ALLOCATEALL, F_PEOFPOSMODE, 0, chunk, 0)
            try:
                reply = fcntl.fcntl(fd, F_PREALLOCATE, request)
            except OSError as e:
                if e.errno != errno.ENOSPC:
                    raise
                chunk >>= 1
                continue
            taken += struct.unpack(FSTORE, reply)[4]
        os.ftruncate(fd, taken)
        return taken
    finally:
        os.close(fd)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: take_space.py FILE LEAVE_MIB")
    print(f"took {take(sys.argv[1], int(sys.argv[2]) << 20) >> 20} MiB")
