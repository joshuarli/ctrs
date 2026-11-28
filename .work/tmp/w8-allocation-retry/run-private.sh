#!/bin/zsh
set -euo pipefail
migration=93126
migration_start="Sun Nov 22 10:27:04 2026"
old=90916
test "$(ps -p "$migration" -o lstart= | xargs)" = "$migration_start"
test "$(ps -p "$migration" -o command= | xargs)" = "zsh .work/tmp/w3-migration-cohort/after-w8.sh"
test "$(ps -p 94343 -o lstart= | xargs)" = "Sun Nov 22 10:29:38 2026"
test "$(ps -p 89109 -o lstart= | xargs)" = "Sun Nov 22 10:18:56 2026"
test "$(ps -p "$old" -o lstart= | xargs)" = "Sun Nov 22 10:22:31 2026"
test "$(ps -p "$old" -o command= | xargs)" = "zsh .work/tmp/w8-allocation-retry/after-w14.sh"
test "$(ps -p "$old" -o pgid= | xargs)" = "$old"
test "$(cat .work/tmp/w8-allocation-retry/run.log)" = "Waiting for the signed Mac release and native comparison queue."
kill -STOP "$migration"
[[ "$(ps -p "$migration" -o state= | xargs)" == T* ]]
/bin/kill -TERM -- "-$old"
result=0
zsh .work/tmp/w8-allocation-retry/private-after-w14.sh >> .work/tmp/w8-allocation-retry/run.log 2>&1 || result=$?
printf 'W8 allocation diagnostic exited %s.\n' "$result" >> .work/tmp/w8-allocation-retry/run.log
test "$(ps -p "$migration" -o lstart= | xargs)" = "$migration_start"
[[ "$(ps -p "$migration" -o state= | xargs)" == T* ]]
kill -CONT "$migration"
exit "$result"
