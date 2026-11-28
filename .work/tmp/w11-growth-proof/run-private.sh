#!/bin/zsh
set -euo pipefail
w5=84287
w5_start="Sun Nov 22 10:11:26 2026"
old=82321
test "$(ps -p "$w5" -o lstart= | xargs)" = "$w5_start"
test "$(ps -p "$w5" -o command= | xargs)" = "zsh .work/tmp/w5-tail-cohort/after-w11.sh"
test "$(ps -p 81487 -o lstart= | xargs)" = "Sun Nov 22 10:05:52 2026"
test "$(ps -p "$old" -o lstart= | xargs)" = "Sun Nov 22 10:07:33 2026"
test "$(ps -p "$old" -o command= | xargs)" = "zsh .work/tmp/w11-growth-proof/after-w12.sh"
test "$(ps -p "$old" -o pgid= | xargs)" = "$old"
test "$(cat .work/tmp/w11-growth-proof/run.log)" = "Waiting for the signed Mac release checks and W12 full-bind cohort."
kill -STOP "$w5"
[[ "$(ps -p "$w5" -o state= | xargs)" == T* ]]
/bin/kill -TERM -- "-$old"
result=0
zsh .work/tmp/w11-growth-proof/private-after-w12.sh >> .work/tmp/w11-growth-proof/run.log 2>&1 || result=$?
printf 'W11 growth diagnostic exited %s.\n' "$result" >> .work/tmp/w11-growth-proof/run.log
test "$(ps -p "$w5" -o lstart= | xargs)" = "$w5_start"
[[ "$(ps -p "$w5" -o state= | xargs)" == T* ]]
kill -CONT "$w5"
exit "$result"
