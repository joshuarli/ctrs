#!/bin/zsh
set -euo pipefail
basedir=.work/tmp/w8-allocation-retry
original=48928
child=49018
migration=93126
migration_start='Sun Nov 22 10:27:04 2026'
migration_command='zsh .work/tmp/w3-migration-cohort/after-w8.sh'
verify_migration() {
    [[ "$(ps -p "$migration" -o lstart= | xargs)" == "$migration_start" ]]
    [[ "$(ps -p "$migration" -o command= | xargs)" == "$migration_command" ]]
    [[ "$(ps -p "$migration" -o state= | xargs)" == T* ]]
}
verify_migration
[[ "$(ps -p "$original" -o lstart= | xargs)" == 'Sun Nov 22 12:05:55 2026' ]]
[[ "$(ps -p "$original" -o command= | xargs)" == "zsh $basedir/run-private.sh" ]]
[[ "$(ps -p "$original" -o pgid= | xargs)" == "$original" ]]
[[ "$(ps -p "$child" -o pgid= | xargs)" == "$original" ]]
[[ "$(ps -p "$child" -o command= | xargs)" == "zsh $basedir/private-after-w14.sh" ]]
[[ "$(ps -p 89109 -o lstart= | xargs)" == 'Sun Nov 22 10:18:56 2026' ]]
[[ "$(ps -p 84287 -o command= | xargs)" == 'zsh .work/tmp/w5-tail-cohort/after-w11.sh' ]]
[[ "$(ps -g "$original" -o command= | sort -u)" == "sleep 10"$'\n'"zsh $basedir/private-after-w14.sh"$'\n'"zsh $basedir/run-private.sh" ]]
[[ "$(tail -n 1 "$basedir/run.log")" == 'Waiting for W14 before collecting W8 allocation and APFS private bytes.' ]]
/bin/kill -KILL -- "-$original"
resume_migration() {
    if verify_migration; then
        kill -CONT "$migration"
    fi
}
trap resume_migration EXIT
result=0
printf '%s\n' 'Pinned the APFS metadata sampler at aba1516.' >> "$basedir/run.log"
zsh "$basedir/metadata-after-w14.sh" >> "$basedir/run.log" 2>&1 || result=$?
printf 'W8 allocation diagnostic exited %s.\n' "$result" >> "$basedir/run.log"
exit "$result"
