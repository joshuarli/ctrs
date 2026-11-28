#!/bin/zsh
set -euo pipefail
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$PWD/.work/tmp"
logs="$PWD/.work/tmp/w2-ttwu-queue"
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS_VERIFY CTRS_SOCKET
space=$(agent-disk-pressure status)
printf '%s\n' "$space"
jaq -e '.available_bytes >= 24 * 1073741824' <<< "$space"
perf-gate-ready -1
sock="unix://$HOME/.orbstack/run/docker.sock"
builder='debian:trixie@sha256:9c6e381421d0f48d1b8133e573f33c185ee16cbf505eda9c4a8a4791b25ea8a6'
id="$(docker --host "$sock" image inspect --format '{{.Id}}' "$builder")"
[[ "$id" == sha256:* ]]
printf 'Builder image ID %s\n' "$id"
name="ctrs-w2-ttwu-$(date +%s)-$$"
printf 'Owned kernel builder %s\n' "$name"
docker --host "$sock" run --rm --pull never --name "$name" --label "dev.ctrs.campaign.run=$name" \
    -v "$logs/kernel:/src:ro" -v "$logs/out:/out" -v "$logs/build-container.sh:/control.sh:ro" \
    "$builder" sh -ec 'apt-get update -qq && apt-get install -y -qq curl xz-utils >/dev/null; exec sh /control.sh'
[[ -s "$logs/out/stock/Image" && -s "$logs/out/no-queue/Image" ]]
! cmp -s "$logs/out/stock/Image" "$logs/out/no-queue/Image"
git diff --no-index --exit-code "$logs/out/stock/.config" "$logs/out/no-queue/.config"
printf 'Built both W2 kernels with identical configuration.\n'
