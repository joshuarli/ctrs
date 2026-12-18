#!/bin/sh
# The linux-musl CI job: build the canonical musl builder image on this runner's
# architecture, then run the workspace tests and the privileged ctrs-init tests in it.
#
# The image is built by the runner's own Docker daemon (no buildx builder, so no
# export of the whole image to a tarball and import back). Cargo's registry and git
# caches live under CARGO_CACHE and the build output under target/, both on the
# host so the caller's actions/cache step can persist them between runs; a warm run
# compiles only the workspace crates.
#
# Environment: PLATFORM (linux/amd64 or linux/arm64), TARGET (the Rust target
# triple, naming the image tag), CTRS_GIT_COMMIT, CARGO_CACHE (a host directory),
# GITHUB_WORKSPACE (defaults to the current directory).
set -eu

: "${PLATFORM:?}" "${TARGET:?}" "${CTRS_GIT_COMMIT:?}" "${CARGO_CACHE:?}"
workspace=${GITHUB_WORKSPACE:-$PWD}
image=ctrs-builder:$TARGET

mkdir -p "$CARGO_CACHE/registry" "$CARGO_CACHE/git" "$workspace/target"

# The containers run as root and own what they write; hand it back so the
# cache save, which runs as the runner user, reads every file.
hand_back() {
  sudo chown -R "$(id -u):$(id -g)" "$workspace/target" "$CARGO_CACHE" || true
}
trap hand_back EXIT
# dash skips the EXIT trap on a signal: hand back, then die by the signal.
trap 'trap - INT; hand_back; kill -s INT "$$"' INT
trap 'trap - TERM; hand_back; kill -s TERM "$$"' TERM

t0=$(date +%s)
phase() {
  now=$(date +%s)
  printf 'ci-phase %s %ss\n' "$1" "$((now - t0))"
  t0=$now
}

# The Dockerfile needs no files from the checkout (it only adds URLs and copies
# from images), so it goes in on stdin and no build context is scanned or sent;
# the restored target/ can be gigabytes.
DOCKER_BUILDKIT=1 docker build --platform "$PLATFORM" --tag "$image" - < "$workspace/Dockerfile"
phase image

in_image() {
  docker run --rm --init --platform "$PLATFORM" -e CI \
    -v "$workspace:/ctrs" \
    -v "$CARGO_CACHE/registry:/root/.cargo/registry" \
    -v "$CARGO_CACHE/git:/root/.cargo/git" \
    -w /ctrs "$@"
}

in_image -e CTRS_GIT_COMMIT "$image" \
  sh -ec 'cargo test --workspace --exclude ctrs-init --lib --tests --no-fail-fast'
phase workspace-tests

in_image --privileged --tmpfs /tmp:exec "$image" \
  sh -ec 'cargo test -p ctrs-init --tests --no-fail-fast'
phase init-tests
