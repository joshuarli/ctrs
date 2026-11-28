#!/bin/zsh
log=.work/tmp/w7-runtime-receipts/cohort.log
for tick in {1..11}; do
    if rg -q '^results:|FAIL' "$log"; then break; fi
    ps -p 24176 -o lstart= | rg -q 'Sun Nov 22 11:20:33 2026' || break
    sleep 5
done
tail -9 "$log"
ps -p 24176,36465 -o pid,stat,lstart,command
