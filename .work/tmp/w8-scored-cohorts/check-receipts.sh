#!/bin/zsh
set -euo pipefail
base=$1
jaq -e '.state == "complete" and .timing_eligible and .completed_records == .planned_records' "$base/status.json" >/dev/null
for directory in "$base"/trials/*; do
    trial=${directory:t}
    index=$((10#${trial%%-*}))
    pair=$(((index+1)/2))
    for boundary in before after; do
        jaq -e '. == []' "$directory/$boundary-orbstack-inventory.json" >/dev/null
        jaq -e '.exit == 0' "$directory/$boundary-gate.json" >/dev/null
    done
    jaq -n -ce --arg trial "$trial" --slurpfile result "$directory/result.json" \
        --slurpfile receipt "$base/pair-$pair-layout/receipt.json" '
        $result[0] as $r | $receipt[0] as $p
        | [$r.pulls[].transfers[] | select(.kind == "blobs" and .method == "GET" and .complete == true)] as $gets
        | select(all($p.layers[]; . as $layer | any($gets[]; .digest == $layer.digest and .bytes == $layer.size)))
        | select($r.correctness and $r.deployment.correctness and $r.errors == [] and $r.resources.status == "ok")
        | select(($r.pulls | length) == 4 and all($r.pulls[]; .exit == 0))
        | select($r.deployment.requests_ok == 1000 and ($r.deployment.reads_ok + $r.deployment.writes_ok) == 1000)
        | {trial: $trial, changed_layer_bytes: ([$p.layers[].size] | add), completed_blob_bytes: ([$gets[].bytes] | add), writes: $r.deployment.writes_ok}
    '
done
