#!/bin/zsh
mode=$1
log=".work/tmp/w14-buffered-modes/$mode.log"
for tick in {1..11}; do
    if [[ -f "$log" ]] && rg -q '^results:|FAIL|Traceback' "$log"; then break; fi
    ps -p 70006 -o lstart= | rg -q 'Sun Nov 22 12:45:34 2026' || break
    sleep 5
done
if [[ -f "$log" ]]; then tail -9 "$log"; fi
tail -4 .work/tmp/w14-buffered-modes/run.log
ps -p 70006,96812 -o pid,stat,lstart
