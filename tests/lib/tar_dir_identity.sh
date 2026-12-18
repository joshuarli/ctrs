#!/bin/sh
# Extracts a small tree with GNU tar into $1 while the kernel evicts every
# unused inode at each 512-byte record, then compares the mode and mtime of
# each extracted directory with the source's. GNU tar checks a directory's
# device and inode number before it restores them once it has made the
# symbolic links it holds back (those whose target leaves the directory, as
# in a Linux source tree), so a directory whose inode number changed on
# eviction fails the extraction. Prints "tar ok".
# Needs GNU tar and a privileged container (drop_caches).
set -eu
dest=$1
mkdir -p /src/a/b/c
i=0
while [ $i -lt 64 ]; do
  echo $i >/src/a/b/c/f$i
  i=$((i + 1))
done
ln -s ../c/f1 /src/a/b/c/link
chmod 0705 /src/a
chmod 0750 /src/a/b
touch -d '2001-02-03 04:05:06' /src/a/b/c /src/a/b /src/a
tar -C /src -cf /tmp/t.tar a
mkdir "$dest"
tar -C "$dest" -b 1 --checkpoint=1 --checkpoint-action='exec=sh -c "echo 2 > /proc/sys/vm/drop_caches"' -xf /tmp/t.tar
want=$(cd /src && stat -c '%n %a %Y' a a/b a/b/c)
got=$(cd "$dest" && stat -c '%n %a %Y' a a/b a/b/c)
[ "$got" = "$want" ] || { printf 'want: %s\ngot:  %s\n' "$want" "$got"; exit 1; }
echo tar ok
