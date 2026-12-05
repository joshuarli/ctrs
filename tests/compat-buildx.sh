#!/bin/sh
# Differential buildx qualification. Drives one buildx driver against the
# engine at DOCKER_HOST and checks each result's artifact: image contents,
# tags, architecture, config metadata and registry manifests. The same cases
# run against the reference engine (Docker Engine 29 with its containerd
# image store, e.g. the dockerd in examples/devbox) and against ctrs; where
# ctrs refuses a request, the case checks that it fails clearly and leaves
# nothing behind. Images kept with their index and attestations are checked
# through docker push and docker save as well: the registry's manifest, the
# RepoDigest and the root docker save writes are one digest.
#
#   DOCKER_HOST=unix://SOCKET tests/compat-buildx.sh default [CASE...]
#   DOCKER_HOST=unix://SOCKET tests/compat-buildx.sh container [CASE...]
#   tests/compat-buildx.sh --list
#
# The ssh case needs ssh-keygen, ssh-agent and ssh-add on the client; the
# secret, ssh and auth cases install packages from Alpine's mirrors inside
# the build. The engine-restart case runs only when named, with
# ENGINE_RESTART set to a command that restarts the engine and returns
# once it answers again. The oci-dest-large case runs only when named: its
# two-platform export is over 1 GiB, so it needs about 5 GiB free on the
# engine and 1.2 GiB under TMPDIR.
#
# `default` uses the engine's own buildx driver (`docker`); `container` an
# explicit docker-container builder this script creates and removes. The
# client configuration (DOCKER_CONFIG, BUILDX_CONFIG) is a scratch directory
# under TMPDIR, so ~/.docker and the caller's builders are never touched.
# Registries are throwaway registry:2 containers this script starts.
# Exits 0 when every selected case passes, 1 otherwise, 2 on usage errors.
set -eu

usage() {
  sed -n '2,28p' "$0" >&2
  exit 2
}

CASES_DEFAULT="tagged provenance-default untagged load push push-loopback loopback-steps builder-unreachable output-image push-nostore docker-dest oci-dest tar-dest local-dest multi-output multi-output-oci annotation-store annotation-push multiplatform-load multiplatform-image multiplatform-push attest-load attest-image secret ssh auth contexts context-local-image cache-local cache-registry cache-inline bake cancel load-oci load-multiplatform-oci load-sbom-oci"
CASES_CONTAINER="tagged untagged load push push-loopback loopback-steps builder-unreachable push-nostore docker-dest oci-dest tar-dest local-dest multi-output-oci annotation-push multiplatform-load multiplatform-push attest-load secret ssh auth contexts cache-local cache-registry cache-inline bake cancel builder-restart load-oci load-multiplatform-oci load-sbom-oci"

CASES_EXTRA="engine-restart oci-dest-large"

[ $# -ge 1 ] || usage
case $1 in
  --list) printf 'default: %s\ncontainer: %s\nnamed only: %s\n' "$CASES_DEFAULT" "$CASES_CONTAINER" "$CASES_EXTRA"; exit 0 ;;
  default) DRIVER=default; ALL=$CASES_DEFAULT ;;
  container) DRIVER=container; ALL=$CASES_CONTAINER ;;
  *) usage ;;
esac
shift
SELECTED=${*:-$ALL}
for c in $SELECTED; do
  case " $ALL $CASES_EXTRA " in *" $c "*) ;; *) echo "unknown $DRIVER case: $c (list with --list)" >&2; exit 2 ;; esac
done

case ${DOCKER_HOST:-} in
  unix://*) ;;
  *) echo "set DOCKER_HOST to the engine's unix socket (unix://...)" >&2; exit 2 ;;
esac
unset DOCKER_CONTEXT DOCKER_DEFAULT_PLATFORM BUILDX_BUILDER
HERE=$(cd "$(dirname "$0")" && pwd)
HELPER=$HERE/lib/compat_buildx.py
HOST_OS=$(uname -s)
if [ -z "${TMPDIR:-}" ]; then
  TMPDIR=$HERE/../.work/tmp
elif [ "$HOST_OS" = Darwin ]; then
  # The docker CLI tells buildx of a SIGINT through a socket it makes at
  # $TMPDIR/docker_cli_<32 hex digits>. Past macOS's 104-byte socket path it
  # runs buildx without one, and an interrupted build never stops.
  tmp_bytes=$(printf %s "${TMPDIR%/}" | wc -c | tr -d ' ')
  case " $SELECTED " in
    *" cancel "*)
      if [ "$tmp_bytes" -gt 59 ]; then
        echo "TMPDIR is longer than 59 bytes, so the docker CLI cannot pass SIGINT on to buildx; use a shorter TMPDIR for the cancel case" >&2
        exit 2
      fi
      ;;
  esac
fi
mkdir -p "$TMPDIR"
SCRATCH=$(mktemp -d "$TMPDIR/compat-buildx.XXXXXXXX")

if ! ENGINE=$(docker version --format '{{.Server.Platform.Name}}'); then
  echo "no engine answers on $DOCKER_HOST" >&2
  exit 1
fi
ARCH=$(docker version --format '{{.Server.Arch}}')
case $ENGINE in Ctrs) CTRS=true ;; *) CTRS=false ;; esac
case $ARCH in arm64) OTHER=linux/amd64 OTHER_UNAME=x86_64 ;; *) OTHER=linux/arm64 OTHER_UNAME=aarch64 ;; esac
PLATFORMS=$(printf 'linux/%s\n%s\n' "$ARCH" "$OTHER" | sort | paste -sd, -)

PLUGIN=$(docker info --format '{{range .ClientInfo.Plugins}}{{if eq .Name "buildx"}}{{.Path}}{{end}}{{end}}')
[ -x "$PLUGIN" ] || { echo "the docker CLI has no buildx plugin" >&2; exit 1; }
export DOCKER_CONFIG="$SCRATCH/docker"
export BUILDX_CONFIG="$SCRATCH/buildx"
mkdir -p "$DOCKER_CONFIG/cli-plugins" "$BUILDX_CONFIG" "$SCRATCH/bin"
ln -s "$PLUGIN" "$DOCKER_CONFIG/cli-plugins/docker-buildx"
# The macOS CLI falls back to the keychain helper when credsStore is unset;
# a file-backed helper keeps credentials inside the scratch directory.
printf '{"auths":{},"credsStore":"compat"}\n' > "$DOCKER_CONFIG/config.json"
ln -s "$HELPER" "$SCRATCH/bin/docker-credential-compat"
PATH=$SCRATCH/bin:$PATH
export PATH

PASS=0
FAIL=0
FAILED=""
RUN=$$
NET=compat-buildx-$RUN
REGC=compat-reg-$RUN
AUTHC=compat-authreg-$RUN
BX=compat-buildx-$RUN
AGENT_PID=""
MADE_IMAGES=""
CASE=setup

ok() { PASS=$((PASS + 1)); printf '  ok   %s: %s\n' "$CASE" "$1"; }
bad() { FAIL=$((FAIL + 1)); FAILED="$FAILED $CASE"; printf '  FAIL %s: %s\n' "$CASE" "$1"; }
check() { if [ "$2" = "$3" ]; then ok "$1 = $3"; else bad "$1: want '$3', got '$2'"; fi; }
contains() {
  case $2 in
    *"$3"*) ok "$1 has '$3'" ;;
    *) bad "$1: want '$3' in: $(printf '%s\n' "$2" | tail -n 3)" ;;
  esac
}

cleanup() {
  if [ "$DRIVER" = container ]; then docker buildx rm -f "$BX" >/dev/null 2>&1 || :; fi
  for i in $MADE_IMAGES; do docker image rm -f "$i" >/dev/null 2>&1 || :; done
  docker rm -f "$REGC" "$AUTHC" >/dev/null 2>&1 || :
  if [ -n "$AGENT_PID" ]; then kill "$AGENT_PID" 2>/dev/null || :; fi
  rm -f "$AGENT_SOCK"
  docker network rm "$NET" >/dev/null 2>&1 || :
  rm -rf "$SCRATCH"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

for image in registry:2 alpine:3.22; do
  docker image inspect "$image" >/dev/null 2>&1 || docker pull -q "$image" >/dev/null
done
docker network create "$NET" >/dev/null
PORT=$(python3 "$HELPER" free-port)
APORT=$(python3 "$HELPER" free-port)
AUTH_USER=compat
AUTH_PASS=pw-$RUN
# A short path: a unix socket path must fit in 104 bytes on macOS.
mkdir -p "$HOME/.s"
AGENT_SOCK=$HOME/.s/compat-$RUN.sock
docker run -d --name "$REGC" --network "$NET" -p "127.0.0.1:$PORT:5000" registry:2 >/dev/null
# What the client and the engine call the registry: the default driver
# pushes from the engine, which reaches published ports at localhost; a
# docker-container builder reaches it by name on the shared network.
CLIENT_REG=127.0.0.1:$PORT
CLIENT_AREG=127.0.0.1:$APORT
if [ "$DRIVER" = default ]; then
  REG=localhost:$PORT
  AREG=localhost:$APORT
  BUILDER=default
else
  REG=$REGC:5000
  AREG=$AUTHC:5000
  printf '[registry."%s"]\n  http = true\n[registry."%s"]\n  http = true\n' "$REG" "$AREG" > "$SCRATCH/buildkitd.toml"
  docker buildx create --name "$BX" --driver docker-container \
    --driver-opt "default-load=true,network=$NET" --buildkitd-config "$SCRATCH/buildkitd.toml" "$DOCKER_HOST" >/dev/null
  BUILDER=$BX
fi
python3 "$HELPER" wait-registry "$CLIENT_REG"

CTX=$SCRATCH/ctx
mkdir -p "$CTX"
cat > "$CTX/Dockerfile" <<'DOCKERFILE'
FROM alpine:3.22
ARG MSG=default
RUN echo "$MSG" > /msg
COPY data.txt /data.txt
LABEL compat.case="$MSG"
CMD ["cat", "/msg", "/data.txt"]
DOCKERFILE
echo "from context" > "$CTX/data.txt"

# build ARG... : one build with this case's MSG; output in $LOG, exit in $RC.
build() {
  LOG=$SCRATCH/$CASE.log
  RC=0
  docker buildx build --builder "$BUILDER" --progress plain --build-arg "MSG=$CASE-$RUN" "$@" "$CTX" > "$LOG" 2>&1 || RC=$?
}

# Each reader prints the value or the command's own error text, so a
# failed read shows up as a mismatch, never as a pass.
image_label() { docker image inspect "$1" --format '{{index .Config.Labels "compat.case"}}' 2>&1 || :; }
image_arch() { docker image inspect "$1" --format '{{.Architecture}}' 2>&1 || :; }
image_run() {
  out=$(docker run --rm "$1" 2>&1) || :
  printf '%s\n' "$out" | tr '\n' ' '
}
listed() {
  if ! names=$(docker image ls --format '{{.Repository}}:{{.Tag}}' 2>&1); then
    printf 'image ls failed: %s\n' "$names"
    return
  fi
  if printf '%s\n' "$names" | grep -qx "$1"; then echo listed; else echo absent; fi
}
registry() { python3 "$HELPER" registry "$CLIENT_REG" "$@" 2>&1 || :; }
oci_label() { python3 "$HELPER" oci-label "$1" 2>&1 || :; }
oci_layout() { python3 "$HELPER" oci-layout "$1" 2>&1 || :; }
archive_tags() { python3 "$HELPER" archive-tags "$1" 2>&1 || :; }
archive_root() { python3 "$HELPER" archive-root "$1" 2>&1 || :; }
repo_digests() { docker image inspect "$1" --format '{{range .RepoDigests}}{{.}} {{end}}' 2>&1 || :; }

expect_image() {
  MADE_IMAGES="$MADE_IMAGES $1"
  check "image ls $1" "$(listed "$1")" listed
  check "label of $1" "$(image_label "$1")" "$CASE-$RUN"
  check "architecture of $1" "$(image_arch "$1")" "$ARCH"
  check "run $1" "$(image_run "$1")" "$CASE-$RUN from context "
}

# refused WHAT NAME...: ctrs's clear refusal of the command logged in LOG,
# with nothing left in the store.
refused() {
  check "build exit" "$RC" 1
  contains "refusal" "$(cat "$LOG")" "$1"
  shift
  for n in "$@"; do check "image ls $n after refusal" "$(listed "$n")" absent; done
}

# push_local NAME: docker tag + docker push to the scratch registry.
push_local() {
  docker tag "$1" "$CLIENT_REG/compat/$CASE:v1" >/dev/null 2>&1 || :
  MADE_IMAGES="$MADE_IMAGES $CLIENT_REG/compat/$CASE:v1"
  docker push -q "$CLIENT_REG/compat/$CASE:v1" >/dev/null 2>&1 || :
}

# root_kept NAME: after push_local, the manifest the registry holds is the
# image's own root: the pushed tag's RepoDigest and the root that docker
# save writes for NAME in index.json name the same digest.
root_kept() {
  pushed=$(registry "compat/$CASE" v1 digest)
  contains "RepoDigests after docker push" "$(repo_digests "$CLIENT_REG/compat/$CASE:v1")" "$CLIENT_REG/compat/$CASE@$pushed"
  docker save -o "$SCRATCH/$CASE.save.tar" "$1" > "$SCRATCH/$CASE.save.log" 2>&1 || :
  check "docker save index.json root" "$(archive_root "$SCRATCH/$CASE.save.tar")" "$pushed"
}

# other_platform NAME: the image's other platform runs with --platform.
other_platform() {
  out=$(docker run --rm --platform "$OTHER" "$1" uname -m 2>&1) || :
  check "run --platform $OTHER" "$(printf '%s' "$out" | tr '\n' ' ')" "$OTHER_UNAME"
}

case_tagged() {
  build -t "compat/$CASE"
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
}

case_untagged() {
  build --iidfile "$SCRATCH/iid"
  check "build exit" "$RC" 0
  id=$(cat "$SCRATCH/iid" 2>&1) || :
  MADE_IMAGES="$MADE_IMAGES $id"
  check "label by image id" "$(image_label "$id")" "$CASE-$RUN"
  check "run by image id" "$(image_run "$id")" "$CASE-$RUN from context "
}

case_load() {
  build -t "compat/$CASE" --load
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
}

case_push() {
  build -t "$REG/compat/$CASE:v1" --push
  check "build exit" "$RC" 0
  check "registry label" "$(registry "compat/$CASE" v1 label)" "$CASE-$RUN"
  if [ "$DRIVER" = default ]; then
    expect_image "$REG/compat/$CASE:v1"
  else
    check "image ls after push" "$(listed "$REG/compat/$CASE:v1")" absent
  fi
}

# push-loopback: --push to the registry by its published address on the
# engine host's loopback. The default driver pushes from the engine host,
# where 127.0.0.1 is that host's; a docker-container builder dials its own
# loopback, where nothing listens.
case_push_loopback() {
  build -t "$CLIENT_REG/compat/$CASE:v1" --push
  if [ "$DRIVER" = default ]; then
    check "build exit" "$RC" 0
    check "registry label" "$(registry "compat/$CASE" v1 label)" "$CASE-$RUN"
    expect_image "$CLIENT_REG/compat/$CASE:v1"
  else
    check "build exit" "$RC" 1
    contains "push error" "$(cat "$LOG")" "connection refused"
    check "registry after the failed push" "$(registry "compat/$CASE" v1 exists | cut -c1-7)" missing
  fi
}

# loopback-steps: a build step's loopback is its own on both drivers. It
# reaches what it serves there itself, and the registry's published port
# at 127.0.0.1 is not the engine host's.
case_loopback_steps() {
  cat > "$CTX/Dockerfile.loopback" <<'DOCKERFILE'
FROM alpine:3.22 AS probe
ARG MSG
ARG PORT
RUN (nc -l -p 5999 -s 127.0.0.1 > /own &) ; sleep 1; echo "$MSG" | nc 127.0.0.1 5999; sleep 1; \
    wget -q -T 3 -O /registry "http://127.0.0.1:$PORT/v2/" || echo unreachable > /registry
FROM scratch
COPY --from=probe /own /registry /
DOCKERFILE
  build -f "$CTX/Dockerfile.loopback" --build-arg "PORT=$PORT" -o "type=local,dest=$SCRATCH/$CASE"
  check "build exit" "$RC" 0
  check "the step's own loopback" "$(cat "$SCRATCH/$CASE/own" 2>&1)" "$CASE-$RUN"
  check "the registry at the step's 127.0.0.1" "$(cat "$SCRATCH/$CASE/registry" 2>&1)" unreachable
}

# builder-unreachable: no container reaches BuildKit's API over a network.
# Docker's default driver serves BuildKit only through the engine socket,
# and a docker-container builder's buildkitd listens on a unix socket alone.
case_builder_unreachable() {
  build -t "compat/$CASE"
  check "build exit" "$RC" 0
  MADE_IMAGES="$MADE_IMAGES compat/$CASE:latest"
  builders=$(docker ps --filter name=buildx_buildkit_ --format '{{.Names}}' 2>&1) || :
  if [ "$DRIVER" = container ]; then
    contains "running builders" "$builders" "buildx_buildkit_${BX}0"
  elif $CTRS; then
    contains "running builders" "$builders" "buildx_buildkit_ctrs-build0"
  fi
  for b in $builders; do
    if ! tcp=$(docker exec "$b" cat /proc/net/tcp /proc/net/tcp6 2>&1); then
      bad "listeners of $b: $tcp"
      continue
    fi
    listening=$(awk '$4 == "0A" { sub(/.*:/, "", $2); print $2 }' <<EOF_TCP
$tcp
EOF_TCP
)
    ports=1234
    for hex in $listening; do
      p=$(printf '%d' "0x$hex")
      case " $ports " in *" $p "*) ;; *) ports="$ports $p" ;; esac
    done
    for ne in $(docker inspect "$b" --format '{{range $n, $e := .NetworkSettings.Networks}}{{$n}}={{$e.IPAddress}} {{end}}'); do
      n=${ne%%=*} ip=${ne#*=}
      open=$(docker run --rm --network "$n" alpine:3.22 sh -c \
        "nc -lk -p 5999 >/dev/null & sleep 1; nc -z -w 3 \$(hostname -i) 5999 && echo control; for p in $ports; do nc -z -w 3 $ip \$p && echo \$p; done" 2>&1) || :
      check "$b at $n $ip: listeners a container reaches (of $ports)" "$(printf '%s' "$open" | tr '\n' ' ')" "control"
    done
  done
}

case_output_image() {
  build -o "type=image,name=compat/$CASE"
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
}

case_push_nostore() {
  build -o "type=registry,name=$REG/compat/$CASE:v1,store=false"
  check "build exit" "$RC" 0
  check "registry label" "$(registry "compat/$CASE" v1 label)" "$CASE-$RUN"
  check "image ls without a local copy" "$(listed "$REG/compat/$CASE:v1")" absent
}

case_docker_dest() {
  build -t "compat/$CASE" -o "type=docker,dest=$SCRATCH/$CASE.tar"
  check "build exit" "$RC" 0
  check "archive RepoTags" "$(archive_tags "$SCRATCH/$CASE.tar")" "compat/$CASE:latest"
  check "image ls (a file export loads nothing)" "$(listed "compat/$CASE:latest")" absent
  docker load -i "$SCRATCH/$CASE.tar" >/dev/null 2>&1 || :
  expect_image "compat/$CASE:latest"
}

case_oci_dest() {
  build -o "type=oci,dest=$SCRATCH/$CASE.tar"
  check "build exit" "$RC" 0
  check "OCI layout label" "$(oci_label "$SCRATCH/$CASE.tar")" "$CASE-$RUN"
}

# oci-dest-large: an OCI export larger than the 1 GiB window each h2 hop
# grants up front arrives whole: every manifest, config and layer the
# index names is in the layout with its digest and size.
case_oci_dest_large() {
  cat > "$CTX/Dockerfile.large" <<'DOCKERFILE'
FROM --platform=$BUILDPLATFORM alpine:3.22 AS gen
RUN dd if=/dev/urandom of=/big bs=1M count=1152 status=none
FROM alpine:3.22
ARG MSG
COPY --from=gen /big /big
LABEL compat.case="$MSG"
DOCKERFILE
  build -f "$CTX/Dockerfile.large" --platform "$PLATFORMS" --provenance=false -o "type=oci,dest=$SCRATCH/$CASE.tar"
  check "build exit" "$RC" 0
  check "OCI layout blobs and platforms" "$(oci_layout "$SCRATCH/$CASE.tar")" "$PLATFORMS"
  check "OCI layout label" "$(oci_label "$SCRATCH/$CASE.tar")" "$CASE-$RUN"
  rm -f "$SCRATCH/$CASE.tar"
}

case_tar_dest() {
  build -o "type=tar,dest=$SCRATCH/$CASE.tar"
  check "build exit" "$RC" 0
  msg=$(tar -xOf "$SCRATCH/$CASE.tar" msg 2>&1) || :
  check "tar /msg" "$msg" "$CASE-$RUN"
}

case_local_dest() {
  build -o "type=local,dest=$SCRATCH/$CASE"
  check "build exit" "$RC" 0
  msg=$(cat "$SCRATCH/$CASE/msg" 2>&1) || :
  check "local /msg" "$msg" "$CASE-$RUN"
}

case_multi_output() {
  build -t "compat/$CASE" -o type=image -o "type=local,dest=$SCRATCH/$CASE"
  check "build exit" "$RC" 0
  msg=$(cat "$SCRATCH/$CASE/msg" 2>&1) || :
  check "local /msg" "$msg" "$CASE-$RUN"
  expect_image "compat/$CASE:latest"
}

case_multi_output_oci() {
  build -t "compat/$CASE" --load -o "type=oci,dest=$SCRATCH/$CASE.tar"
  check "build exit" "$RC" 0
  check "OCI layout label" "$(oci_label "$SCRATCH/$CASE.tar")" "$CASE-$RUN"
  expect_image "compat/$CASE:latest"
}

case_annotation_store() {
  build -o "type=image,name=compat/$CASE,annotation.org.opencontainers.image.title=$CASE"
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
  push_local "compat/$CASE:latest"
  check "annotation after docker push" "$(registry "compat/$CASE" v1 annotation:org.opencontainers.image.title)" "$CASE"
  root_kept "compat/$CASE:latest"
}

case_annotation_push() {
  build -o "type=registry,name=$REG/compat/$CASE:v1,store=false,annotation.org.opencontainers.image.title=$CASE"
  check "build exit" "$RC" 0
  check "registry annotation" "$(registry "compat/$CASE" v1 annotation:org.opencontainers.image.title)" "$CASE"
}

# multiplatform WHY ARG...: a two-platform build into the local store. WHY
# is buildx's own refusal subject for --load on ctrs, which reports no
# containerd image store, or empty where ctrs keeps the index as Docker does.
multiplatform() {
  why=$1
  shift
  build -t "compat/$CASE" --platform "linux/$ARCH,$OTHER" --provenance=false "$@"
  if $CTRS && [ -n "$why" ]; then
    refused "$why" "compat/$CASE:latest"
    return
  fi
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
  other_platform "compat/$CASE:latest"
  push_local "compat/$CASE:latest"
  check "platforms after docker push" "$(registry "compat/$CASE" v1 platforms)" "$PLATFORMS"
  root_kept "compat/$CASE:latest"
}

case_multiplatform_load() { multiplatform "manifest lists" --load; }
case_multiplatform_image() { multiplatform ""; }

case_multiplatform_push() {
  build -o "type=registry,name=$REG/compat/$CASE:v1,store=false" --platform "linux/$ARCH,$OTHER" --provenance=false
  check "build exit" "$RC" 0
  check "registry platforms" "$(registry "compat/$CASE" v1 platforms)" "$PLATFORMS"
}

# attest WHY ARG...: SBOM and provenance into the local store; WHY as for
# multiplatform.
attest() {
  why=$1
  shift
  build -t "compat/$CASE" --sbom=true --provenance=mode=max "$@"
  if $CTRS && [ -n "$why" ]; then
    refused "$why" "compat/$CASE:latest"
    return
  fi
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
  push_local "compat/$CASE:latest"
  check "attestations after docker push" "$(registry "compat/$CASE" v1 attestations)" 1
  root_kept "compat/$CASE:latest"
}

case_attest_load() { attest "manifest lists" --load; }
case_attest_image() { attest ""; }

# provenance-default: buildx's own provenance, which it asks of every
# default-driver build, stays with the image in the local store.
case_provenance_default() {
  build -t "compat/$CASE"
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
  push_local "compat/$CASE:latest"
  check "attestations after docker push" "$(registry "compat/$CASE" v1 attestations)" 1
  root_kept "compat/$CASE:latest"
}

# step_ran LOG MARKER: whether a RUN step printing MARKER executed, as
# plain progress shows its output (`#7 0.214 MARKER`); a step answered
# from a cache, local or imported, prints nothing.
step_ran() {
  if grep -Eq "^#[0-9]+ [0-9.]+ $2\$" "$1"; then echo ran; else echo cached; fi
}

case_secret() {
  printf 'file-secret-%s\n' "$RUN" > "$SCRATCH/secret.txt"
  cat > "$CTX/Dockerfile.secret" <<'DOCKERFILE'
FROM alpine:3.22
RUN --mount=type=secret,id=file,required=true --mount=type=secret,id=env,env=ENV_SECRET,required=true \
    cat /run/secrets/file > /got && echo "$ENV_SECRET" >> /got
ARG MSG
LABEL compat.case="$MSG"
CMD ["cat", "/got"]
DOCKERFILE
  COMPAT_ENV_SECRET=env-secret-$RUN
  export COMPAT_ENV_SECRET
  build -f "$CTX/Dockerfile.secret" -t "compat/$CASE" --secret "id=file,src=$SCRATCH/secret.txt" --secret id=env,env=COMPAT_ENV_SECRET
  check "build exit" "$RC" 0
  MADE_IMAGES="$MADE_IMAGES compat/$CASE:latest"
  check "secrets seen by RUN" "$(image_run "compat/$CASE:latest")" "file-secret-$RUN env-secret-$RUN "
  check "label of compat/$CASE:latest" "$(image_label "compat/$CASE:latest")" "$CASE-$RUN"
}

case_ssh() {
  rm -f "$SCRATCH/id" "$SCRATCH/id.pub" "$AGENT_SOCK"
  ssh-keygen -q -t ed25519 -N '' -C "compat-$RUN" -f "$SCRATCH/id"
  agent=$(ssh-agent -s -a "$AGENT_SOCK")
  AGENT_PID=$(printf '%s\n' "$agent" | sed -n 's/^SSH_AGENT_PID=\([0-9]*\);.*/\1/p')
  SSH_AUTH_SOCK=$AGENT_SOCK
  export SSH_AUTH_SOCK
  ssh-add -q "$SCRATCH/id"
  fp=$(ssh-keygen -lf "$SCRATCH/id.pub")
  cat > "$CTX/Dockerfile.ssh" <<'DOCKERFILE'
FROM alpine:3.22
RUN apk add --no-cache openssh-client >/dev/null
RUN --mount=type=ssh ssh-add -l > /keys
ARG MSG
LABEL compat.case="$MSG"
CMD ["cat", "/keys"]
DOCKERFILE
  build -f "$CTX/Dockerfile.ssh" -t "compat/$CASE" --ssh default
  check "build exit" "$RC" 0
  MADE_IMAGES="$MADE_IMAGES compat/$CASE:latest"
  check "forwarded agent's keys" "$(image_run "compat/$CASE:latest")" "$fp "
}

# auth: a base pushed by one build and pulled by the next, both through a
# registry that refuses anonymous access, with the client's credentials.
case_auth() {
  hash=$(docker run --rm alpine:3.22 sh -c "apk add -q apache2-utils >/dev/null && htpasswd -Bbn $AUTH_USER $AUTH_PASS") || { bad "htpasswd: $hash"; return; }
  printf '%s\n' "$hash" > "$SCRATCH/htpasswd"
  docker run -d --name "$AUTHC" --network "$NET" -p "127.0.0.1:$APORT:5000" -v "$SCRATCH/htpasswd:/auth/htpasswd:ro" \
    -e REGISTRY_AUTH=htpasswd -e REGISTRY_AUTH_HTPASSWD_REALM=compat -e REGISTRY_AUTH_HTPASSWD_PATH=/auth/htpasswd registry:2 >/dev/null
  python3 "$HELPER" wait-registry "$CLIENT_AREG"
  for host in "$AREG" "$CLIENT_AREG"; do
    printf '{"ServerURL":"%s","Username":"%s","Secret":"%s"}' "$host" "$AUTH_USER" "$AUTH_PASS" | "$SCRATCH/bin/docker-credential-compat" store
  done
  build -t "$AREG/compat/authbase:v1" --push
  MADE_IMAGES="$MADE_IMAGES $AREG/compat/authbase:v1"
  check "push with credentials" "$RC" 0
  check "anonymous read refused" "$(registry_at "$CLIENT_AREG" "" compat/authbase v1 exists)" "missing (HTTP Error 401: Unauthorized)"
  check "pushed base" "$(registry_at "$CLIENT_AREG" "$AUTH_USER:$AUTH_PASS" compat/authbase v1 label)" "$CASE-$RUN"
  printf 'FROM %s/compat/authbase:v1\nLABEL compat.derived=yes\n' "$AREG" > "$CTX/Dockerfile.auth"
  build -f "$CTX/Dockerfile.auth" -t "compat/$CASE" --pull
  check "pull with credentials" "$RC" 0
  expect_image "compat/$CASE:latest"
}

case_contexts() {
  mkdir -p "$SCRATCH/extra"
  printf 'extra-%s\n' "$RUN" > "$SCRATCH/extra/extra.txt"
  cat > "$CTX/Dockerfile.ctx" <<'DOCKERFILE'
FROM base
COPY --from=extra extra.txt /extra.txt
ARG MSG
LABEL compat.case="$MSG"
CMD ["cat", "/extra.txt", "/etc/alpine-release"]
DOCKERFILE
  build -f "$CTX/Dockerfile.ctx" -t "compat/$CASE" --build-context "extra=$SCRATCH/extra" --build-context base=docker-image://alpine:3.22
  check "build exit" "$RC" 0
  MADE_IMAGES="$MADE_IMAGES compat/$CASE:latest"
  contains "named directory context" "$(image_run "compat/$CASE:latest")" "extra-$RUN"
  contains "docker-image:// context" "$(image_run "compat/$CASE:latest")" " 3.22."
}

# context-local-image: a docker-image:// context naming an image that only
# the engine's own store has, which the docker driver resolves locally.
case_context_local_image() {
  CASE=context-local-base
  build -t compat/context-local-base
  CASE=context-local-image
  MADE_IMAGES="$MADE_IMAGES compat/context-local-base:latest"
  printf 'FROM base\nRUN cat /msg > /from-base\nCMD ["cat", "/from-base"]\n' > "$CTX/Dockerfile.localctx"
  build -f "$CTX/Dockerfile.localctx" -t "compat/$CASE" --build-context base=docker-image://compat/context-local-base:latest
  check "build exit" "$RC" 0
  MADE_IMAGES="$MADE_IMAGES compat/$CASE:latest"
  check "built on the local image" "$(image_run "compat/$CASE:latest")" "context-local-base-$RUN "
}

# cache CACHE-TO CACHE-FROM: a build exporting its cache, the builder's
# cache pruned, then a build importing it, whose RUN step must be cached.
cache() {
  cat > "$CTX/Dockerfile.cache" <<'DOCKERFILE'
FROM alpine:3.22
ARG MSG
RUN echo "$MSG" > /msg && echo cache-step
CMD ["cat", "/msg"]
DOCKERFILE
  to=$1
  from=$2
  shift 2
  build -f "$CTX/Dockerfile.cache" --cache-to "$to" "$@"
  check "build exporting cache" "$RC" 0
  check "first build ran the step" "$(step_ran "$LOG" cache-step)" ran
  prune=$(docker buildx prune --builder "$BUILDER" -af 2>&1) || bad "prune: $prune"
  build -f "$CTX/Dockerfile.cache" --cache-from "$from" -t "compat/$CASE"
  check "build importing cache" "$RC" 0
  check "imported step" "$(step_ran "$LOG" cache-step)" cached
  MADE_IMAGES="$MADE_IMAGES compat/$CASE:latest"
  check "run compat/$CASE:latest" "$(image_run "compat/$CASE:latest")" "$CASE-$RUN "
}

case_cache_local() { cache "type=local,dest=$SCRATCH/cache,mode=max" "type=local,src=$SCRATCH/cache"; }
case_cache_registry() { cache "type=registry,ref=$REG/compat/cache:buildcache,mode=max" "type=registry,ref=$REG/compat/cache:buildcache"; }
case_cache_inline() {
  MADE_IMAGES="$MADE_IMAGES $REG/compat/inline:v1"
  cache type=inline "type=registry,ref=$REG/compat/inline:v1" -t "$REG/compat/inline:v1" --push
}

# bake: two targets, one built on the other, from the context directory
# (bake grants filesystem access below the working directory only).
case_bake() {
  cat > "$CTX/docker-bake.hcl" <<HCL
group "default" {
  targets = ["app", "tool"]
}
target "app" {
  context = "."
  args = { MSG = "$CASE-$RUN" }
  tags = ["compat/bake-app"]
}
target "tool" {
  context = "."
  contexts = { app = "target:app" }
  dockerfile-inline = "FROM app\nRUN echo tool > /tool\nCMD [\"cat\", \"/msg\", \"/tool\"]\n"
  tags = ["compat/bake-tool"]
}
HCL
  LOG=$SCRATCH/$CASE.log
  RC=0
  (cd "$CTX" && docker buildx bake --builder "$BUILDER" --progress plain) > "$LOG" 2>&1 || RC=$?
  check "bake exit" "$RC" 0
  expect_image compat/bake-app:latest
  MADE_IMAGES="$MADE_IMAGES compat/bake-tool:latest"
  check "dependent target" "$(image_run compat/bake-tool:latest)" "$CASE-$RUN tool "
}

# slow_build: a build whose RUN step blocks until stopped, in the
# background; waits until the step runs. Sets SLOW_PID. The step's command
# line carries this run's marker, so step_alive can find it; the trailing
# `true` keeps sh from exec-ing sleep in its place.
slow_build() {
  cat > "$CTX/Dockerfile.slow" <<DOCKERFILE
FROM alpine:3.22
RUN echo "slow-$CASE-$RUN" && sleep 600 && true
DOCKERFILE
  LOG=$SCRATCH/$CASE.log
  docker buildx build --builder "$BUILDER" --progress plain --build-arg "MSG=$CASE-$RUN" -f "$CTX/Dockerfile.slow" -t "compat/$CASE" "$CTX" > "$LOG" 2>&1 &
  SLOW_PID=$!
  for _ in $(seq 120); do
    if grep -Eq "^#[0-9]+ [0-9.]+ slow-$CASE-$RUN\$" "$LOG" 2>/dev/null; then
      check "slow step" "$(step_alive running)" running
      return 0
    fi
    sleep 1
  done
  bad "the slow step never started: $(tail -n 3 "$LOG")"
}

# step_alive: whether the slow step still runs where BuildKit runs it: in
# the builder container, or for the reference's docker driver in dockerd's
# own namespace, which is where this script then runs.
# step_alive WANT: waits up to 20 s for the step to be in state WANT
# (running or stopped) and prints the state it ends in.
step_alive() {
  if [ "$DRIVER" = container ]; then
    where="docker exec buildx_buildkit_${BX}0"
  elif $CTRS; then
    where="docker exec buildx_buildkit_ctrs-build0"
  else
    where=""
  fi
  for _ in $(seq 20); do
    if $where pgrep -f "slow-$CASE-$RUN" >/dev/null 2>&1; then state=running; else state=stopped; fi
    [ "$state" = "$1" ] && break
    sleep 1
  done
  echo "$state"
}

# after_interruption: the interrupted build failed, its step stopped, it
# left no image, and the builder serves the next build.
after_interruption() {
  RC=0
  wait "$SLOW_PID" || RC=$?
  if [ "$RC" -ne 0 ]; then ok "interrupted build exit $RC"; else bad "interrupted build exit 0"; fi
  check "interrupted step" "$(step_alive stopped)" stopped
  check "image ls after interruption" "$(listed "compat/$CASE:latest")" absent
  interrupted=$CASE
  CASE=$interrupted-next
  build -t "compat/$CASE"
  check "next build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
  CASE=$interrupted
}

case_cancel() {
  slow_build
  kill -INT "$SLOW_PID"
  after_interruption
}

case_builder_restart() {
  slow_build
  docker restart -t 2 "buildx_buildkit_${BX}0" >/dev/null
  after_interruption
}

# load_oci ARG...: an OCI layout export loaded with docker load.
load_oci() {
  build -t "compat/$CASE" -o "type=oci,dest=$SCRATCH/$CASE.tar" "$@"
  check "export exit" "$RC" 0
  LOG=$SCRATCH/$CASE.load.log
  RC=0
  docker load -i "$SCRATCH/$CASE.tar" > "$LOG" 2>&1 || RC=$?
  check "load exit" "$RC" 0
  expect_image "compat/$CASE:latest"
}

case_load_oci() { load_oci; }

case_load_multiplatform_oci() {
  load_oci --platform "linux/$ARCH,$OTHER" --provenance=false
  other_platform "compat/$CASE:latest"
  push_local "compat/$CASE:latest"
  check "platforms after docker push" "$(registry "compat/$CASE" v1 platforms)" "$PLATFORMS"
  root_kept "compat/$CASE:latest"
}

case_load_sbom_oci() {
  load_oci --sbom=true
  push_local "compat/$CASE:latest"
  check "attestations after docker push" "$(registry "compat/$CASE" v1 attestations)" 1
  root_kept "compat/$CASE:latest"
}

# engine-restart: the build cache and images survive an engine restart
# between builds; a build the restart cuts off fails and leaves nothing.
case_engine_restart() {
  if [ -z "${ENGINE_RESTART:-}" ]; then
    bad "set ENGINE_RESTART to a command that restarts the engine"
    return
  fi
  cat > "$CTX/Dockerfile.cache" <<'DOCKERFILE'
FROM alpine:3.22
ARG MSG
RUN echo "$MSG" > /msg && echo cache-step
CMD ["cat", "/msg"]
DOCKERFILE
  build -f "$CTX/Dockerfile.cache" -t "compat/$CASE"
  check "build before the restart ran the step" "$(step_ran "$LOG" cache-step)" ran
  restarted=$(sh -c "$ENGINE_RESTART" 2>&1) || bad "ENGINE_RESTART: $restarted"
  MADE_IMAGES="$MADE_IMAGES compat/$CASE:latest"
  check "image after the restart" "$(image_run "compat/$CASE:latest")" "$CASE-$RUN "
  build -f "$CTX/Dockerfile.cache" -t "compat/$CASE"
  check "build after the restart" "$RC" 0
  check "cache after the restart" "$(step_ran "$LOG" cache-step)" cached
  CASE=engine-restart-during
  slow_build
  restarted=$(sh -c "$ENGINE_RESTART" 2>&1) || bad "ENGINE_RESTART: $restarted"
  after_interruption
  CASE=engine-restart
}

# registry_at HOST:PORT USER:PASSWORD ARG...: a registry read with
# optional basic credentials.
registry_at() {
  COMPAT_REGISTRY_AUTH=$2 python3 "$HELPER" registry "$1" "$3" "$4" "$5" 2>&1 || :
}

printf 'Engine: %s %s (%s), client %s, %s, driver %s\n' "$ENGINE" "$(docker version --format '{{.Server.Version}}')" "$ARCH" \
  "$(docker version --format '{{.Client.Version}}')" "$(docker buildx version)" "$DRIVER"
for CASE in $SELECTED; do
  printf '== %s\n' "$CASE"
  "case_$(printf '%s' "$CASE" | tr - _)"
done
printf '\n%s passed, %s failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || { printf 'failed cases:%s\n' "$FAILED"; exit 1; }
