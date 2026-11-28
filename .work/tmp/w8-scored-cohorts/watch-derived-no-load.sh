#!/bin/zsh
log=.work/tmp/w8-scored-cohorts/run.log
receipt=.work/native-perf/results/w8-paired-99ec4b7d32de/status.json
for tick in {1..11}; do
    if [[ -f "$receipt" ]] || rg -q 'FAIL|^W8 scored cohort: derived under_load= True' <(awk '/^W8 scored cohort: derived under_load= False$/{show=1} show' "$log"); then break; fi
    ps -p 22312 -o lstart= | rg -q 'Sun Nov 22 11:16:28 2026' || break
    sleep 5
done
tail -8 "$log"
if [[ -f "$receipt" ]]; then cat "$receipt"; fi
