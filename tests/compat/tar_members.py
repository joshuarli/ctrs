"""Reads a tar archive on stdin, as `docker export` and `docker cp` write one.

  tar_members.py list NAME...   each named member in archive order:
                                KIND MODE SIZE NAME[ -> LINK], MODE as the
                                header has it (octal), KIND one of f d l h c b p
  tar_members.py typed          how many members carry file-type bits in MODE
  tar_members.py times NAME...  each named member's mtime, in seconds
  tar_members.py strip NAME...  the archive without the named members and
                                what is under them, written to stdout
  tar_members.py write          writes, instead of reading, an archive of a
                                directory t whose members have set times
                                (TIMES), one a hard link and one a symlink
  tar_members.py owned          writes an archive of a directory o whose
                                members have set owners (OWNERS), one a
                                set-uid file, one a hard link to it, one a
                                symlink, and one with ids only PAX can hold
"""

import io
import sys
import tarfile

KINDS = {
    tarfile.REGTYPE: "f",
    tarfile.AREGTYPE: "f",
    tarfile.DIRTYPE: "d",
    tarfile.SYMTYPE: "l",
    tarfile.LNKTYPE: "h",
    tarfile.CHRTYPE: "c",
    tarfile.BLKTYPE: "b",
    tarfile.FIFOTYPE: "p",
}


# The members `write` makes and their mtimes; t/h is a hard link to t/f.
TIMES = {"t": 1000000000, "t/sub": 1100000000, "t/f": 1200000000, "t/l": 1300000000, "t/zero": 0, "t/zdir": 0}


# The members `owned` makes: kind, uid, gid and mode; o/h is a hard link to o/f.
OWNERS = {
    "o": (tarfile.DIRTYPE, 502, 20, 0o755),
    "o/f": (tarfile.REGTYPE, 1001, 1002, 0o4755),
    "o/l": (tarfile.SYMTYPE, 1003, 1004, 0o777),
    "o/h": (tarfile.LNKTYPE, 1005, 1006, 0o644),
    "o/big": (tarfile.REGTYPE, 3000000, 3000001, 0o2644),
}


def name(member: tarfile.TarInfo) -> str:
    return member.name.rstrip("/")


def write() -> None:
    out = tarfile.open(fileobj=sys.stdout.buffer, mode="w|", format=tarfile.PAX_FORMAT)
    for path, kind in (("t", tarfile.DIRTYPE), ("t/sub", tarfile.DIRTYPE), ("t/zdir", tarfile.DIRTYPE), ("t/f", tarfile.REGTYPE), ("t/h", tarfile.LNKTYPE), ("t/l", tarfile.SYMTYPE), ("t/zero", tarfile.REGTYPE), ("t/sub/g", tarfile.REGTYPE)):
        m = tarfile.TarInfo(path)
        m.type = kind
        m.mode = 0o755 if kind == tarfile.DIRTYPE else 0o644
        m.mtime = TIMES.get(path, 1400000000)
        m.linkname = {"t/h": "t/f", "t/l": "f"}.get(path, "")
        data = b"x\n" if kind == tarfile.REGTYPE else b""
        m.size = len(data)
        out.addfile(m, io.BytesIO(data))
    out.close()


def owned() -> None:
    out = tarfile.open(fileobj=sys.stdout.buffer, mode="w|", format=tarfile.PAX_FORMAT)
    for path, (kind, uid, gid, mode) in OWNERS.items():
        m = tarfile.TarInfo(path)
        m.type, m.uid, m.gid, m.mode, m.mtime = kind, uid, gid, mode, 1000000000
        m.uname, m.gname = "someone", "somegroup"
        m.linkname = {"o/h": "o/f", "o/l": "f"}.get(path, "")
        data = b"x\n" if kind == tarfile.REGTYPE else b""
        m.size = len(data)
        out.addfile(m, io.BytesIO(data))
    out.close()


def main() -> int:
    command, wanted = sys.argv[1], sys.argv[2:]
    if command == "write":
        write()
        return 0
    if command == "owned":
        owned()
        return 0
    archive = tarfile.open(fileobj=sys.stdin.buffer, mode="r|")
    if command == "strip":
        out = tarfile.open(fileobj=sys.stdout.buffer, mode="w|", format=tarfile.PAX_FORMAT)
        for m in archive:
            if any(name(m) == w or name(m).startswith(w + "/") for w in wanted):
                continue
            m.mode &= 0o7777
            out.addfile(m, archive.extractfile(m) if m.isreg() else None)
        out.close()
        return 0
    typed = 0
    for m in archive:
        typed += m.mode > 0o7777
        if name(m) not in wanted:
            continue
        if command == "list":
            link = f" -> {m.linkname}" if m.linkname else ""
            print(f"{KINDS.get(m.type, m.type)} {m.mode:o} {m.size} {name(m)}{link}")
        elif command == "times":
            print(f"{name(m)} {int(m.mtime)}")
    if command == "typed":
        print(typed)
    return 0


if __name__ == "__main__":
    sys.exit(main())
