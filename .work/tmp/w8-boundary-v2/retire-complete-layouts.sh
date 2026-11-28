#!/bin/zsh
set -euo pipefail
export PATH="/opt/homebrew/bin:$PATH"
run_id=$1
shift
terminal=complete
records=20
case "$run_id" in
    w8-paired-a56d7a800f7b|w8-paired-99ec4b7d32de|w8-paired-6cef19315162|w8-paired-bb12ddc88484|w8-paired-d6badc7e5d7e) ;;
    w8-paired-5527bdad376c) terminal=failed ;;
    w8-paired-9075cc26943d|w8-paired-cf3c016e3ac2|w8-paired-eb317bd82df9|w8-paired-fa188fe00a13) records=2 ;;
    *) printf 'Run is outside the reviewed completed W8 cohorts.\n' >&2; exit 2 ;;
esac
pressure=0
agent-disk-pressure status || pressure=$?
(( pressure == 1 )) || exit 0
evidence="$PWD/.work/native-perf/results/$run_id"
[[ ! -L "$evidence" ]]
jaq -e --arg terminal "$terminal" --argjson records "$records" '
    .state == $terminal and .completed_records == $records and .planned_records == $records and
    .error == null and .cleanup_error == null and .stopped_reason == null' \
    "$evidence/status.json" >/dev/null
layouts=()
for pair in "$@"; do
    [[ "$pair" == <1-10> ]]
    layout="$evidence/pair-$pair-layout"
    [[ -d "$layout" && ! -L "$layout" ]]
    identity=$(stat -f '%d %i' "$layout")
    jaq -ce -s --argjson pair "$pair" --slurpfile receipt "$layout/receipt.json" '
      map(select(.pair_id == $pair)) |
      length == 2 and (map(.engine)|sort) == ["ctrs","orbstack"] and
      all(.[]; .paired_inputs.receipt == $receipt[0] and .correctness.ok and
        .measurement_valid == true and .validation_errors == [])
    ' "$evidence/trials.jsonl" >/dev/null
    lsof_status=0
    open_files=$(lsof -nP +D "$layout" 2>&1) || lsof_status=$?
    [[ $lsof_status == 1 && -z "$open_files" ]]
    [[ "$(stat -f '%d %i' "$layout")" == "$identity" ]]
    layouts+=("$layout")
done
for layout in "${layouts[@]}"; do
    rm -r -- "$layout"
    test ! -e "$layout"
    printf 'Retired completed generated layout %s\n' "$layout"
done
agent-disk-pressure status
