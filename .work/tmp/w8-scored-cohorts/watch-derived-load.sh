#!/bin/zsh
log=.work/tmp/w8-scored-cohorts/run.log
receipt=.work/native-perf/results/w8-paired-6cef19315162/status.json
for tick in {1..11}; do
    if [[ -f "$receipt" ]] || rg -q 'FAIL|Restored the verified legacy' <(awk '/^W8 scored cohort: derived under_load= True$/{show=1} show' "$log"); then break; fi
    ps -p 22312 -o lstart= | rg -q 'Sun Nov 22 11:16:28 2026' || break
    sleep 5
done
tail -8 "$log"
if [[ -f "$receipt" ]]; then cat "$receipt"; fi
