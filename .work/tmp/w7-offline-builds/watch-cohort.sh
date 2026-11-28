#!/bin/zsh
log=.work/tmp/w7-offline-builds/cohort.log
for tick in {1..11}; do
    if rg -q '^results:|FAIL' "$log"; then break; fi
    ps -p 36465 -o lstart= | rg -q 'Sun Nov 22 11:37:37 2026' || break
    sleep 5
done
tail -9 "$log"
ps -p 36465,45377 -o pid,stat,lstart,command
