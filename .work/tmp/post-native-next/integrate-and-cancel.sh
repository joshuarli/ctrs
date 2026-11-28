#!/bin/zsh
set -euo pipefail
root=$PWD
lane="$root/.work/wt/macos-fixture-entrypoints"
receipt="$root/.work/native-perf/pyramid/20261122T161048Z/summary.json"
base=7eb4859b2568d941941116c260ad6a388fb69771
candidate=1c78508cec37fc063036c24172a75bddbb9c474a
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
wait_for_process() {
    local pid=$1 started=$2
    while [[ "$(ps -p "$pid" -o lstart= | xargs)" == "$started" ]]; do
        sleep 10
    done
}
printf 'Waiting for W6 parent (57342) and W11 export (59652).\n'
wait_for_process 57342 "Sun Nov 22 08:10:46 2026"
wait_for_process 59652 "Sun Nov 22 08:31:31 2026"
jaq -e '[.workloads[].name] == ["w2-api:cohort", "w14-idle-resume:cohort", "w6-build:memory6144"]' "$receipt"
test "$(git -C "$lane" rev-parse HEAD)" = "$candidate"
test -z "$(git -C "$lane" status --porcelain)"
git diff --check "$base..$candidate"
make -C "$lane" test-bench > "$root/.work/tmp/post-native-next/test-bench.log" 2>&1
tail -5 "$root/.work/tmp/post-native-next/test-bench.log"
git fetch origin main
test "$(git branch --show-current)" = main
test "$(git rev-parse HEAD)" = "$base"
test "$(git rev-parse origin/main)" = "$base"
test -z "$(git status --porcelain)"
test "$(git -C "$lane" rev-parse HEAD)" = "$candidate"
test -z "$(git -C "$lane" status --porcelain)"
git merge --ff-only "$candidate"
git push origin main
python3 bench/native/pyramid.py run \
    --name w8-cancel-ctrs-retained --name w8-cancel-ctrs-derived \
    --name w8-cancel-orbstack-retained --name w8-cancel-orbstack-derived
