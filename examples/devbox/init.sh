#!/bin/sh
set -eu
cg=/sys/fs/cgroup
# cgroup v2 refuses to delegate controllers from a cgroup that still holds
# processes, so this container's own processes move to a leaf first.
if [ -f "$cg/cgroup.controllers" ] && [ ! -d "$cg/init" ]; then
    mkdir "$cg/init"
    controllers=$(sed -e 's/ / +/g' -e 's/^/+/' "$cg/cgroup.controllers")
    tries=0
    until {
        while read -r pid; do
            printf '%s\n' "$pid" >"$cg/init/cgroup.procs" 2>/dev/null || :
        done <"$cg/cgroup.procs"
        printf '%s\n' "$controllers" >"$cg/cgroup.subtree_control"
    } 2>/dev/null; do
        tries=$((tries + 1))
        if [ "$tries" -ge 20 ]; then
            printf 'devbox-init: cannot delegate cgroup controllers (%s)\n' "$controllers" >&2
            exit 1
        fi
    done
fi
mkdir -p /work /var/lib/docker
# Each start is a new PID namespace, so a pidfile left by a killed dockerd is
# stale, and dockerd refuses to start when it names a live pid, even its own.
rm -f /var/run/docker.pid /var/run/docker/containerd/containerd.pid
exec dockerd --host=unix:///var/run/docker.sock "$@"
