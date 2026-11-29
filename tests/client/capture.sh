#!/bin/sh
# Records the pinned Docker CLI's answers to cases.txt against
# fake_engine.py into expected/. Run from the repository root:
#   tests/client/capture.sh [/opt/homebrew/bin/docker] [NAME...]
# With names, only those cases are recorded again.
set -eu
docker=${1:-/opt/homebrew/bin/docker}
[ "$#" -gt 0 ] && shift
here=tests/client
"$docker" --version | grep -q 'Docker version 29.10.0,' || { echo "capture.sh: $docker is not Docker CLI 29.10.0" >&2; exit 1; }
scratch=${TMPDIR:-$PWD/.work/tmp}
mkdir -p "$scratch"
work=$(mktemp -d "$scratch/c1capture.XXXXXX")
# The sockets' paths must fit macOS's 104 bytes: a short name in /tmp for them.
short=$(mktemp -u /tmp/c1cap.XXXXXX)
ln -s "$work" "$short"
# One engine for each answer set (routes file and API version) a case
# names in its options column, started when a case first needs it.
pids=
trap 'kill $pids 2>/dev/null; rm -f "$short"; rm -rf "$work"' EXIT
mkdir -p "$here/expected" "$work/config"
only=" $* "
grep -v '^#' "$here/cases.txt" > "$work/cases"
while IFS='	' read -r name args options; do
    if [ "$only" != "  " ]; then
        case $only in *" $name "*) ;; *) continue ;; esac
    fi
    routes=routes.txt api=1.47
    for option in $options; do
        case $option in routes=*) routes=${option#routes=} ;; api=*) api=${option#api=} ;; esac
    done
    sock=$short/$(printf '%s-%s' "$routes" "$api" | tr -c 'a-z0-9-' _).sock
    if [ ! -S "$sock" ]; then
        python3 -I "$here/fake_engine.py" "$sock" "$routes" "$api" > /dev/null 2>&1 < /dev/null & pids="$pids $!"
        while [ ! -S "$sock" ]; do sleep 0.1; done
    fi
    : > "$sock.log"
    eval "set -- $args"
    code=0
    env -i PATH=/usr/bin:/bin HOME="$work" TZ=UTC DOCKER_CONFIG="$work/config" "$docker" -H "unix://$sock" "$@" < /dev/null > "$here/expected/$name.out" 2> "$here/expected/$name.err" || code=$?
    echo "$code" > "$here/expected/$name.code"
    cp "$sock.log" "$here/expected/$name.requests"
done < "$work/cases"
