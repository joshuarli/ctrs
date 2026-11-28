#!/bin/zsh
set -euo pipefail
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$PWD/.work/tmp" PYTHONDONTWRITEBYTECODE=1
unset DOCKER_HOST DOCKER_CONTEXT DOCKER_TLS_VERIFY CTRS_SOCKET BUILDX_BUILDER
predecessor=41403
started='Sun Nov 22 14:19:22 2026'
[[ "$(ps -p "$predecessor" -o command= | xargs)" == 'zsh .work/tmp/mac-failure/run.sh' ]]
[[ "$(ps -p "$predecessor" -o lstart= | xargs)" == "$started" ]]
printf 'Waiting for the current Mac queue before retrying the HTTPie freeze and cohort.\n'
while [[ "$(ps -p "$predecessor" -o lstart= | xargs)" == "$started" &&
         "$(ps -p "$predecessor" -o state= | xargs)" != Z* ]]; do
    sleep 10
done
test ! -e .work/tmp/mac-httpie-freeze/freeze.json
test ! -e .work/tmp/mac-httpie-freeze/httpie-arm64.tar
printf 'Starting the corrected HTTPie asset freeze.\n'
zsh .work/tmp/mac-httpie-freeze/after-runtime-kernel-identity.sh > .work/tmp/mac-httpie-freeze/freeze-retry.log 2>&1
printf 'The pinned HTTPie asset is ready. Starting the admission and paired cohort.\n'
zsh .work/tmp/mac-httpie-cohort/after-freeze.sh > .work/tmp/mac-httpie-cohort/retry.log 2>&1
