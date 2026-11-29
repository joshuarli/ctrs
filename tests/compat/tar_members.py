"""Reads a tar archive on stdin, as `docker export` and `docker cp` write one.

  tar_members.py list NAME...   each named member in archive order:
                                KIND MODE SIZE NAME[ -> LINK], MODE as the
                                header has it (octal), KIND one of f d l h c b p
  tar_members.py typed          how many members carry file-type bits in MODE
  tar_members.py times NAME...  each named member's mtime, in seconds
  tar_members.py strip NAME...  the archive without the named members and
                                what is under them, written to stdout
"""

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


def name(member: tarfile.TarInfo) -> str:
    return member.name.rstrip("/")


def main() -> int:
    command, wanted = sys.argv[1], sys.argv[2:]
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
