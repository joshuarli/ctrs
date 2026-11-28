#!/bin/sh
# Differential buildx qualification. Drives one buildx driver against the
# engine at DOCKER_HOST and checks each result's artifact: image contents,
# tags, architecture, config metadata and registry manifests. The same cases
# run against the reference engine (Docker Engine 29 with its containerd
# image store, e.g. the dockerd in examples/devbox) and against ctrs; where
# ctrs refuses a request, the case checks that it fails clearly and leaves
# nothing behind.
#
#   DOCKER_HOST=unix://SOCKET tests/compat-buildx.sh default [CASE...]
#   DOCKER_HOST=unix://SOCKET tests/compat-buildx.sh container [CASE...]
#   tests/compat-buildx.sh --list
#
# `default` uses the engine's own buildx driver (`docker`); `container` an
# explicit docker-container builder this script creates and removes. The
# client configuration (DOCKER_CONFIG, BUILDX_CONFIG) is a scratch directory
# under TMPDIR, so ~/.docker and the caller's builders are never touched.
# Registries are throwaway registry:2 containers this script starts.
# Exits 0 when every selected case passes, 1 otherwise, 2 on usage errors.
set -eu

usage() {
  sed -n '2,19p' "$0" >&2
  exit 2
}

CASES_DEFAULT="tagged untagged load push output-image push-nostore docker-dest oci-dest tar-dest local-dest multi-output multi-output-oci annotation-store annotation-push multiplatform-load multiplatform-image multiplatform-push attest-load attest-image"
CASES_CONTAINER="tagged untagged load push push-nostore docker-dest oci-dest tar-dest local-dest multi-output-oci annotation-push multiplatform-load multiplatform-push attest-load"

[ $# -ge 1 ] || usage
case $1 in
  --list) printf 'default: %s\ncontainer: %s\n' "$CASES_DEFAULT" "$CASES_CONTAINER"; exit 0 ;;
  default) DRIVER=default; ALL=$CASES_DEFAULT ;;
  container) DRIVER=container; ALL=$CASES_CONTAINER ;;
  *) usage ;;
esac
shift
SELECTED=${*:-$ALL}
for c in $SELECTED; do
  case " $ALL " in *" $c "*) ;; *) echo "unknown $DRIVER case: $c (list with --list)" >&2; exit 2 ;; esac
done

case ${DOCKER_HOST:-} in
  unix://*) ;;
  *) echo "set DOCKER_HOST to the engine's unix socket (unix://...)" >&2; exit 2 ;;
esac
unset DOCKER_CONTEXT DOCKER_DEFAULT_PLATFORM BUILDX_BUILDER
HERE=$(cd "$(dirname "$0")" && pwd)
HELPER=$HERE/lib/compat_buildx.py
if [ -z "${TMPDIR:-}" ]; then
  TMPDIR=$HERE/../.work/tmp
fi
mkdir -p "$TMPDIR"
SCRATCH=$(mktemp -d "$TMPDIR/compat-buildx.XXXXXXXX")

if ! ENGINE=$(docker version --format '{{.Server.Platform.Name}}'); then
  echo "no engine answers on $DOCKER_HOST" >&2
  exit 1
fi
ARCH=$(docker version --format '{{.Server.Arch}}')
case $ENGINE in Ctrs) CTRS=true ;; *) CTRS=false ;; esac
case $ARCH in arm64) OTHER=linux/amd64 ;; *) OTHER=linux/arm64 ;; esac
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
BX=compat-buildx-$RUN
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
  docker rm -f "$REGC" >/dev/null 2>&1 || :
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
docker run -d --name "$REGC" --network "$NET" -p "127.0.0.1:$PORT:5000" registry:2 >/dev/null
# What the client and the engine call the registry: the default driver
# pushes from the engine, which reaches published ports at localhost; a
# docker-container builder reaches it by name on the shared network.
CLIENT_REG=127.0.0.1:$PORT
if [ "$DRIVER" = default ]; then
  REG=localhost:$PORT
  BUILDER=default
else
  REG=$REGC:5000
  printf '[registry."%s"]\n  http = true\n' "$REG" > "$SCRATCH/buildkitd.toml"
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
archive_tags() { python3 "$HELPER" archive-tags "$1" 2>&1 || :; }

expect_image() {
  MADE_IMAGES="$MADE_IMAGES $1"
  check "image ls $1" "$(listed "$1")" listed
  check "label of $1" "$(image_label "$1")" "$CASE-$RUN"
  check "architecture of $1" "$(image_arch "$1")" "$ARCH"
  check "run $1" "$(image_run "$1")" "$CASE-$RUN from context "
}

# refused WHAT NAME...: ctrs's clear refusal, with nothing left in the store.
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
  if $CTRS; then
    refused "annotation" "compat/$CASE:latest"
    return
  fi
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
  push_local "compat/$CASE:latest"
  check "annotation after docker push" "$(registry "compat/$CASE" v1 annotation:org.opencontainers.image.title)" "$CASE"
}

case_annotation_push() {
  build -o "type=registry,name=$REG/compat/$CASE:v1,store=false,annotation.org.opencontainers.image.title=$CASE"
  check "build exit" "$RC" 0
  check "registry annotation" "$(registry "compat/$CASE" v1 annotation:org.opencontainers.image.title)" "$CASE"
}

# multiplatform WHY ARG...: a two-platform build into the local store. ctrs
# keeps one platform per image, so it must refuse rather than keep one; WHY
# is the refusal's subject (buildx's own for --load, ctrs's for the docker
# driver's default image export).
multiplatform() {
  why=$1
  shift
  build -t "compat/$CASE" --platform "linux/$ARCH,$OTHER" --provenance=false "$@"
  if $CTRS; then
    refused "$why" "compat/$CASE:latest"
    return
  fi
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
  push_local "compat/$CASE:latest"
  check "platforms after docker push" "$(registry "compat/$CASE" v1 platforms)" "$PLATFORMS"
}

case_multiplatform_load() { multiplatform "manifest lists" --load; }
case_multiplatform_image() { multiplatform "platform"; }

case_multiplatform_push() {
  build -o "type=registry,name=$REG/compat/$CASE:v1,store=false" --platform "linux/$ARCH,$OTHER" --provenance=false
  check "build exit" "$RC" 0
  check "registry platforms" "$(registry "compat/$CASE" v1 platforms)" "$PLATFORMS"
}

# attest WHY ARG...: SBOM and provenance into the local store, which keeps
# no attestations on ctrs; WHY as for multiplatform.
attest() {
  why=$1
  shift
  build -t "compat/$CASE" --sbom=true --provenance=mode=max "$@"
  if $CTRS; then
    refused "$why" "compat/$CASE:latest"
    return
  fi
  check "build exit" "$RC" 0
  expect_image "compat/$CASE:latest"
  push_local "compat/$CASE:latest"
  check "attestations after docker push" "$(registry "compat/$CASE" v1 attestations)" 1
}

case_attest_load() { attest "manifest lists" --load; }
case_attest_image() { attest "attestation"; }

printf 'Engine: %s %s (%s), client %s, %s, driver %s\n' "$ENGINE" "$(docker version --format '{{.Server.Version}}')" "$ARCH" \
  "$(docker version --format '{{.Client.Version}}')" "$(docker buildx version)" "$DRIVER"
for CASE in $SELECTED; do
  printf '== %s\n' "$CASE"
  "case_$(printf '%s' "$CASE" | tr - _)"
done
printf '\n%s passed, %s failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || { printf 'failed cases:%s\n' "$FAILED"; exit 1; }
