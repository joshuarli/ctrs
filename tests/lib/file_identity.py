#!/usr/bin/env python3
"""Checks that a file keeps one identity, (st_dev, st_ino), through lstat,
stat and fstat of an open descriptor, across lookups, opens and rewrites:
the bind-identity cases of tests/e2e.sh run it in containers (CTRS-230).

  file_identity.py ROOT TREE

ROOT holds a file `file` and a directory `dir`, and the caller may write
ROOT. The check compares the three identities of each, rewrites
ROOT/TREE.tmp 50 times comparing them after each rewrite, and removes
ROOT/TREE with shutil.rmtree, which refuses a directory whose identities
differ. Prints "identity ok" and exits 0, or prints "identity changed: "
with the first three differences and how many there were, and exits 1.
"""
import os
import shutil
import sys

REWRITES = 50


def opened(path: str) -> os.stat_result:
    fd = os.open(path, os.O_RDONLY)
    try:
        return os.fstat(fd)
    finally:
        os.close(fd)


def differences(what: str, path: str) -> list[str]:
    seen = [('lstat', os.lstat(path)), ('stat', os.stat(path)), ('fstat', opened(path))]
    first_name, first = seen[0]
    return [
        f'{what} {first_name} {first.st_dev}:{first.st_ino} {name} {st.st_dev}:{st.st_ino}'
        for name, st in seen[1:]
        if (st.st_dev, st.st_ino) != (first.st_dev, first.st_ino)
    ]


def main(root: str, tree: str) -> int:
    bad = differences('file', os.path.join(root, 'file'))
    bad += differences('dir', os.path.join(root, 'dir'))
    rewritten = os.path.join(root, f'{tree}.tmp')
    for i in range(REWRITES):
        with open(rewritten, 'w') as w:
            w.write(f'{i}\n')
        bad += differences(f'rewrite {i}', rewritten)
    try:
        shutil.rmtree(os.path.join(root, tree))
    except OSError as e:
        bad.append(f'rmtree: {e}')
    if bad:
        print(f'identity changed: {"; ".join(bad[:3])} ({len(bad)} in all)')
        return 1
    print('identity ok')
    return 0


if __name__ == '__main__':
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    sys.exit(main(sys.argv[1], sys.argv[2]))
