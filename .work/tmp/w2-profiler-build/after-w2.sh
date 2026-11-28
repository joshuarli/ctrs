#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w2-leaf-macos"
receipt="$root/.work/native-perf/pyramid/20261122T171635Z/summary.json"
expected_revision=c10a9cfb80c5e3b661339a4315206616ccae9e66
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
printf 'Waiting for the W2 cohort queue (PID 66449).\n'
while [[ "$(ps -p 66449 -o lstart= | xargs)" == "Sun Nov 22 09:16:35 2026" ]]; do
    sleep 10
done
jaq -e '[.workloads[].name] == ["w2-container-to-container-fixed-work-c8:cohort", "w2-published-port-fixed-offered-rate:cohort", "w2-container-to-container-fixed-offered-rate:cohort"]' "$receipt"
test "$(git -C "$lane" rev-parse HEAD)" = "$expected_revision"
test -z "$(git -C "$lane" status --porcelain)"
perf-gate-ready -1
output=$(mktemp -d "$root/.work/tmp/w2-profiler-build/candidate.XXXXXX")
printf 'Build outputs: %s\n' "$output"
orb="unix://$HOME/.orbstack/run/docker.sock"
for leg in first second; do
    docker -H "$orb" buildx build --builder default --no-cache \
        --platform linux/arm64 --output "type=local,dest=$output/$leg" \
        "$lane/bench/native/fixtures/w2-profiler" > "$output/$leg.log" 2>&1
    shasum -a 256 "$output/$leg/native-tools.tar.gz"
done
cmp "$output/first/native-tools.tar.gz" "$output/second/native-tools.tar.gz"
cmp "$output/first/packages.tsv" "$output/second/packages.tsv"
cat "$output/first/perf-version.txt"
printf 'Both uncached profiler archives match. Native guest validation is pending.\n'
