#!/bin/sh
# Records the pinned Docker CLI's answers to cases.txt against
# fake_engine.py into expected/. Run from the repository root:
#   tests/client/capture.sh [/opt/homebrew/bin/docker]
set -eu
docker=${1:-/opt/homebrew/bin/docker}
here=tests/client
"$docker" --version | grep -q 'Docker version 29.10.0,' || { echo "capture.sh: $docker is not Docker CLI 29.10.0" >&2; exit 1; }
scratch=${TMPDIR:-$PWD/.work/tmp}
mkdir -p "$scratch"
work=$(mktemp -d "$scratch/c1capture.XXXXXX")
# The socket's path must fit macOS's 104 bytes: a short name in /tmp for it.
short=$(mktemp -u /tmp/c1cap.XXXXXX)
ln -s "$work" "$short"
sock=$short/engine.sock
python3 -I "$here/fake_engine.py" "$sock" & pid=$!
trap 'kill $pid 2>/dev/null; rm -f "$short"; rm -rf "$work"' EXIT
while [ ! -S "$sock" ]; do sleep 0.1; done
mkdir -p "$here/expected" "$work/config"
grep -v '^#' "$here/cases.txt" | while IFS='	' read -r name args part; do
    : > "$sock.log"
    eval "set -- $args"
    code=0
    env -i PATH=/usr/bin:/bin HOME="$work" TZ=UTC DOCKER_CONFIG="$work/config" "$docker" -H "unix://$sock" "$@" > "$here/expected/$name.out" 2> "$here/expected/$name.err" || code=$?
    echo "$code" > "$here/expected/$name.code"
    cp "$sock.log" "$here/expected/$name.requests"
done
