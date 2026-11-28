#!/bin/zsh
set -euo pipefail
for block in "$@"; do
    for engine in ctrs orbstack; do
        for mode in off on; do
            dir="$block/$engine/$mode"
            [[ -f "$dir/result.json" && -f "$dir/host-cpu.json" ]] || continue
            for boundary in before after; do
                jaq -n -ce --arg block "${block:t}" --arg engine "$engine" --arg mode "$mode" \
                    --arg boundary "$boundary" --slurpfile gate "$dir/$boundary-gate.json" \
                    --slurpfile processes "$dir/$boundary-processes.json" \
                    --slurpfile cpu "$dir/host-cpu.json" --slurpfile ownership "$dir/running-engine.json" '
                  $gate[0] as $g | $processes[0] as $p | $cpu[0] as $c
                  | ($ownership[0].required_processes // []) as $owned
                  | ($g.stderr | split("\n") | map(select(test("^\\s*\\* pid="))
                     | split("pid=")[1] | split(" ")[0] | tonumber)) as $hot
                  | ($p.stdout | split("\n") | map(split(" ") | map(select(. != "")))) as $process_rows
                  | [$hot[] as $pid |
                     select(any($owned[]; .pid == $pid and .kernel_start_identity != null and
                       (. as $owner | any($process_rows[];
                         .[0] == ($pid|tostring) and (.[3:8]|join(" ")) == $owner.start_identity)
                       and all($c.before.procs, $c.after.procs; any(.[]; .pid == $pid and
                          .kernel_start_identity == $owner.kernel_start_identity))))) | $pid] as $verified
                  | {block:$block, engine:$engine, mode:$mode, boundary:$boundary, gate_exit:$g.exit,
                     hot_pids:$hot, unverified_hot_pids:($hot-$verified), foreign_cpu_cores:$c.foreign_cpu_cores}
                '
            done
        done
    done
done
