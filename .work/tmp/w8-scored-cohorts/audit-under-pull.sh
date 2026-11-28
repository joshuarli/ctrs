#!/bin/zsh
set -euo pipefail
base=$1
for directory in "$base"/trials/*; do
    [[ -f "$directory/after-gate.json" && -f "$directory/after-orbstack-inventory.json" ]] || continue
    trial=${directory:t}
    jaq -n -ce --arg trial "$trial" --slurpfile client "$directory/client-result.json" \
        --slurpfile items "$directory/under-pull-items.json" --slurpfile trace "$directory/completions.jsonl" \
        --slurpfile coverage "$directory/under-pull-coverage.json" --slurpfile result "$directory/result.json" '
      $client[0] as $c | $items[0] as $stored | $coverage[0] as $windows | $result[0] as $r
      | select($c.counts == {reads:35159,writes:14841,errors:0} and $c.errors == [] and ($trace|length) == 50000)
      | select(($stored | length) == 15341 and ($c.writes | length) == 14841)
      | select(($stored | sort_by(.[0])) == (([$stored[] | select(.[0] | startswith("item-"))] +
             [$c.writes[] | [.name,.payload]]) | sort_by(.[0])))
      | select([$windows[].name] == ["api", "marked", "postgres", "redis"])
      | select($r.deployment.correctness and $r.deployment.requests_ok == 1000)
      | [$windows[] | . as $window | {
            name, recorded: .completion_count,
            raw: ([$trace[] | select(.completion_monotonic >= $window.begin_monotonic
                   and .completion_monotonic <= $window.end_monotonic)] | length)
          }] as $checks
      | select(all($checks[]; .raw > 0 and .raw == .recorded))
      | {trial:$trial, operation_count:($trace|length), writes: $c.counts.writes,
         overlap: [$checks[] | {name, completion_count:.raw}], resources: $r.resources.status}
    '
done
