#!/bin/zsh
set -euo pipefail
root=$PWD
export PATH="/opt/homebrew/bin:$PATH"
waiter=19907
waiter_started='Sun Nov 22 21:30:30 2026'
previous=97495
previous_started='Sun Nov 22 20:45:59 2026'
check_waiter() {
    [[ "$(ps -p "$waiter" -o lstart= | xargs)" == "$waiter_started" &&
       "$(ps -p "$waiter" -o command= | xargs)" == 'zsh .work/tmp/w8-derived-load-retry/queue.sh' ]]
}
resume() {
    if check_waiter && [[ "$(ps -p "$waiter" -o state= | xargs)" == T* ]]; then
        kill -CONT "$waiter"
    fi
}
trap resume EXIT
check_waiter
[[ "$(ps -p "$waiter" -o state= | xargs)" == T* ]]
printf 'Waiting for the W13 control before retiring completed private guest copies.\n'
while [[ "$(ps -p "$previous" -o lstart= | xargs)" == "$previous_started" &&
         "$(ps -p "$previous" -o state= | xargs)" != Z* ]]; do
    sleep 5
done
check_waiter
[[ "$(ps -p "$waiter" -o state= | xargs)" == T* ]]
retire_guest() {
    local engine="$1" evidence="$2" selected="$3"
    local disk="$engine/data/vm/data.img"
    local before opened open_rc
    [[ -d "$engine" && ! -L "$engine" && -f "$disk" && ! -L "$disk" ]]
    [[ ! -e "$engine/run/docker.sock" && ! -e "$engine/run/docker.sock.pid" ]]
    jaq -se "$selected" "$evidence/trials.jsonl" >/dev/null
    python3 - "$evidence" "$engine/run/docker.sock" <<'PY'
import json
from pathlib import Path
import sys

evidence = Path(sys.argv[1])
records = [json.loads(p.read_text()) for p in evidence.glob('trials/*/ownership.json')]
if sum(row.get('socket') == sys.argv[2] for row in records) != 10:
    raise SystemExit('private daemon receipt count differs from the completed cohort')
PY
    before=$(stat -f '%d %i' "$disk")
    open_rc=0
    opened=$(lsof -nP "$disk" 2>&1) || open_rc=$?
    [[ $open_rc == 1 && -z "$opened" && "$(stat -f '%d %i' "$disk")" == "$before" ]]
    rm -- "$disk"
    printf 'Retired stopped generated guest copy %s\n' "$disk"
}
agent-disk-pressure status || true
retire_guest "$root/.work/native-perf/engines/ctrs-candidate-20261122T213657-5cd3" \
    "$root/.work/native-perf/results/base-20261122T213657-5cd3" \
    'length == 20 and all(.[]; .correctness.ok and .validation_errors == [])'
space=$(agent-disk-pressure status || true)
printf '%s\n' "$space"
if jaq -e '.available_bytes < 50 * 1073741824' <<< "$space" >/dev/null; then
    for ttl in 250 50; do
        retire_guest "$root/.work/tmp/refusal.WMYzJq/$ttl" \
            "$root/.work/native-perf/results/w10-refusal-250-vs-50-2df6176ae0-$ttl" \
            'length == 10 and all(.[]; .correctness.ok and .validation_errors == [])'
        space=$(agent-disk-pressure status || true)
        printf '%s\n' "$space"
        if jaq -e '.available_bytes >= 50 * 1073741824' <<< "$space" >/dev/null; then break; fi
    done
fi
