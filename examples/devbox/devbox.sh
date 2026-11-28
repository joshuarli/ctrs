#!/bin/sh
set -eu

usage() {
    cat >&2 <<'EOF'
usage: devbox.sh create [DOCKER-RUN-OPTION...]
       devbox.sh start | stop | shell
       devbox.sh exec COMMAND [ARG...]

A long-lived privileged arm64 Linux container on the ctrs engine, running its
own Docker Engine. /work and /var/lib/docker are ext4 named volumes on the
engine's data disk and survive stop, start and engine restarts.

  create  build the image and start the devbox; extra options go to docker run
          (for example -v "$HOME/src:$HOME/src:ro" to rsync from the Mac)
  start   start a stopped devbox and wait for its Docker Engine
  stop    stop it; its Docker Engine stops its own containers first
  shell   an interactive shell in /work
  exec    run a command in /work

Environment: CTRS_SOCKET selects the engine (default
~/.local/share/ctrs/run/docker.sock); DEVBOX_NAME names the container, its
image and the prefix of its volumes (default devbox); DEVBOX_PACKAGES adds
Alpine packages to the image at create. To change packages, docker rm the
stopped container and create again; the volumes are kept. Every docker command goes to that
socket, never to a docker context, and the script refuses an endpoint that is
not ctrs.
EOF
    exit 2
}

[ "$#" -ge 1 ] || usage
cmd=$1
shift
case $cmd in
    create | start | stop | shell) ;;
    exec) [ "$#" -ge 1 ] || usage ;;
    *) usage ;;
esac

socket=${CTRS_SOCKET:-$HOME/.local/share/ctrs/run/docker.sock}
name=${DEVBOX_NAME:-devbox}
image=ctrs-devbox-$name:1
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
unset DOCKER_CONTEXT
DOCKER_HOST=unix://$socket
export DOCKER_HOST

if ! engine=$(docker version --format '{{.Server.Platform.Name}}' 2>/dev/null); then
    printf 'devbox: no engine answers on %s; start it with: ctrs engine start\n' "$socket" >&2
    exit 1
fi
if [ "$engine" != Ctrs ]; then
    printf 'devbox: %s is %s, not ctrs; set CTRS_SOCKET to the ctrs socket\n' "$socket" "$engine" >&2
    exit 1
fi

exists() {
    docker container inspect "$name" >/dev/null 2>&1
}

ready() {
    tries=0
    until docker exec "$name" timeout 5 docker info >/dev/null 2>&1; do
        tries=$((tries + 1))
        if [ "$tries" -ge 60 ]; then
            printf 'devbox: Docker Engine in %s did not answer within 60 s; last log lines:\n' "$name" >&2
            docker logs --tail 20 "$name" >&2 || :
            exit 1
        fi
        sleep 1
    done
    printf 'devbox: %s ready (DEVBOX_NAME=%s devbox.sh shell)\n' "$name" "$name"
}

case $cmd in
    create)
        if exists; then
            printf 'devbox: %s exists; use devbox.sh start\n' "$name" >&2
            exit 1
        fi
        docker build --build-arg "DEVBOX_PACKAGES=${DEVBOX_PACKAGES:-}" -t "$image" "$here"
        docker run -d --name "$name" --hostname "$name" --privileged --restart unless-stopped --stop-timeout 60 \
            -v "$name-docker:/var/lib/docker" -v "$name-work:/work" "$@" "$image" >/dev/null
        ready
        ;;
    start)
        docker start "$name" >/dev/null
        ready
        ;;
    stop)
        exec docker stop -t 60 "$name"
        ;;
    shell)
        exec docker exec -it -w /work "$name" sh -l
        ;;
    exec)
        if [ -t 0 ] && [ -t 1 ]; then
            exec docker exec -it -w /work "$name" "$@"
        fi
        exec docker exec -i -w /work "$name" "$@"
        ;;
esac
