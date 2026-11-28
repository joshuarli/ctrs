#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/mac-runtime-checks"
release="$root/.work/wt/mac-layer-release"
logs="$root/.work/tmp/mac-runtime-checks"
binary="$release/target/release/ctrs"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_DEFAULT_PLATFORM BUILDX_BUILDER
unset CTRS_DATA_DIR CTRS_SOCKET CTRS_STATE_DIR CTRS_CPUS CTRS_MEMORY_MIB CTRS_TEST_FSEVENTS_GATE SOAK
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for the signed release and W12 watcher cohorts.\n'
wait_for_process 79285 "Sun Nov 22 10:01:27 2026"
wait_for_process 93126 "Sun Nov 22 10:27:04 2026"
wait_for_process 94343 "Sun Nov 22 10:29:38 2026"
test "$(git -C "$lane" rev-parse HEAD)" = 2b603fc9d99a88cc6e2546b544febfac5f9ee64d
test "$(git -C "$release" rev-parse --short HEAD)" = 99db1aa
test -z "$(git -C "$lane" status --porcelain)"
test -z "$(git -C "$release" status --porcelain)"
git -C "$lane" diff --exit-code 99db1aa HEAD -- Cargo.toml Cargo.lock .cargo crates guest xtask
codesign --verify --strict --verbose=2 "$binary"
codesign --display --xml --entitlements - "$binary" > "$logs/entitlements.plist"
/usr/libexec/PlistBuddy -c 'Print :com.apple.security.virtualization' "$logs/entitlements.plist" | rg -x true
export CTRS_BINARY="$binary" CTRS_GUEST_DIR="$release/guest/out"
shasum -a 256 "$binary" "$CTRS_GUEST_DIR"/{Image,initramfs.cpio} > "$logs/artifacts.before.sha256"
shasum -a 256 -c "$logs/artifacts.before.sha256"

scratch=$(mktemp -d "$root/.work/tmp/mrt.XXXXXX")
export DOCKER_CONFIG="$scratch/docker" BUILDX_CONFIG="$scratch/buildx"
mkdir -p "$DOCKER_CONFIG" "$BUILDX_CONFIG" "$scratch/daemon-home" "$lane/.work/tmp"
ln -s "$HOME/.docker/cli-plugins" "$DOCKER_CONFIG/cli-plugins"
printf 'Private runtime directory: %s\n' "$scratch"

failed=0
capture() {
    local name=$1
    shift
    if "$@" > "$logs/$name.log" 2>&1; then
        printf '%s passed\n' "$name"
    else
        printf '%s exited %s\n' "$name" "$?"
        failed=1
    fi
}
cd "$lane"
export CARGO_TARGET_DIR="$release/target" CARGO_ENCODED_RUSTFLAGS=""
capture workspace make test
capture smoke conformance/smoke.sh
if cargo test -p ctrs-init --target aarch64-unknown-linux-musl --release --no-run --message-format=json \
        > "$logs/guest-test-build.jsonl" 2> "$logs/guest-test-build.stderr.log"; then
    printf 'guest-test-build passed\n'
else
    printf 'guest-test-build exited %s\n' "$?"
    failed=1
fi

export CTRS_SOCKET="$scratch/docker.sock" CTRS_DATA_DIR="$scratch/data" CTRS_STATE_DIR="$scratch/state"
export CTRS_TEST_FSEVENTS_GATE="$scratch/gate/lose" CTRS_DAEMON_LOG="$logs/daemon.log"
export DOCKER_HOST="unix://$CTRS_SOCKET"
env HOME="$scratch/daemon-home" CTRS_LOG=debug "$binary" daemon > "$CTRS_DAEMON_LOG" 2>&1 &
daemon_pid=$!
daemon_started=$(ps -p "$daemon_pid" -o lstart= | xargs)
stop_owned_daemon() {
    if [[ -n "$daemon_started" && "$(ps -p "$daemon_pid" -o lstart= | xargs)" == "$daemon_started" ]]; then
        kill -TERM "$daemon_pid" 2>/dev/null || :
    fi
    wait "$daemon_pid" 2>/dev/null || :
}
trap stop_owned_daemon EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
for attempt in {1..80}; do
    if [[ -S "$CTRS_SOCKET" ]]; then
        break
    fi
    kill -0 "$daemon_pid"
    sleep 1
done
test -S "$CTRS_SOCKET"
test "$(docker version --format '{{.Server.Platform.Name}}/{{.Server.Arch}}')" = 'Ctrs/arm64'
docker info --format '{{.KernelVersion}}' | rg -- '-ctrs$'
test -f "$CTRS_SOCKET.pid"
test "$(awk 'NR == 1 { print $1 }' "$CTRS_SOCKET.pid")" = "$daemon_pid"
capture watch-recovery tests/watch-recovery.sh
capture fuse-inode-bound tests/fuse-inode-bound.sh

if guest_test=$(jaq -r 'select(.reason == "compiler-artifact" and .target.name == "ctrs-init" and .profile.test and .executable != null) | .executable' "$logs/guest-test-build.jsonl") &&
        [[ -f "$guest_test" && -x "$guest_test" ]]; then
    capture guest-layers docker run --rm --user 0 --mount "type=bind,src=$guest_test,dst=/layer-tests,readonly" alpine /layer-tests linux::layers::tests::
    for test_name in concatenated_gzip_members_form_one_layer truncated_gzip_never_commits_a_layer; do
        rg -q "test linux::layers::tests::$test_name \\.\\.\\. ok" "$logs/guest-layers.log" || failed=1
    done
else
    printf 'Guest test executable missing or ambiguous.\n'
    failed=1
fi

capture e2e tests/e2e.sh
shasum -a 256 -c "$logs/artifacts.before.sha256"
codesign --verify --strict --verbose=2 "$binary"
exit "$failed"
