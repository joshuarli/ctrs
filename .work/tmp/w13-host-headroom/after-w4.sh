#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/w13-host-headroom"
logs="$root/.work/tmp/w13-host-headroom"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
printf 'Waiting for the W4 pipeline and existing native queue.\n'
while [[ "$(ps -p 7068 -o lstart= | xargs)" == "Sun Nov 22 10:50:42 2026" ]]; do
    sleep 10
done
test "$(git -C "$lane" rev-parse HEAD)" = 7f07f1860f36ce729798f75f0e25f4a58bad2b83
test -z "$(git -C "$lane" status --porcelain)"
test "$(uname -s)/$(uname -m)" = Darwin/arm64
tool="$lane/bench/native/diagnostics/w13_host_headroom.py"
python3 "$tool" --attempts 1 --size-bytes 1048576 > "$logs/smoke.jsonl"
jaq -se 'length == 4 and all(.ok and .verified_bytes == 1048576)' "$logs/smoke.jsonl"
perf-gate-ready -1 > "$logs/before.log" 2>&1
python3 "$tool" > "$logs/host.jsonl"
perf-gate-ready -1 > "$logs/after.log" 2>&1
jaq -se 'length == 20 and all(.ok and .verified_bytes == 1073741824)
    and (group_by([.direction,.streams]) | length == 4 and all(length == 5))' "$logs/host.jsonl"
printf 'Verified host capacity records: %s\n' "$logs/host.jsonl"
