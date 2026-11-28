#!/bin/zsh
set -euo pipefail
root=$1
engine=$2
export PATH="/opt/homebrew/bin:$PATH"
raw="$root/trials.jsonl"
jaq -e '
    .status == "passed" and .cleanup_errors == [] and .error == null
' "$root/driver-result.json" >/dev/null
jaq -e --arg engine "$engine" '
    .engine == $engine and .correctness.ok and all(.correctness.checks[]; . == true) and
    .validation_errors == [] and (.cycles | length >= 6) and
    all(.cycles[]; .exact_state and .retained_seed_rows == 500 and .successful_operations == 5000) and
    .resources.cycle_growth.minimum_coverage_met
' "$raw" >/dev/null
for cycle_dir in "$root/$engine"/cycle-*(/N); do
    cycle_number=${cycle_dir##*-}
    jaq -ce --argjson cycle "$cycle_number" \
        --slurpfile trial "$raw" \
        --slurpfile stats "$cycle_dir/storage-attribution.json" \
        --slurpfile memory "$cycle_dir/memory-after-observation.json" \
        --slurpfile writes "$cycle_dir/acknowledged-writes.json" \
        --slurpfile before "$cycle_dir/persisted-items.json" \
        --slurpfile removed "$cycle_dir/explicitly-deleted-items.json" \
        --slurpfile remaining "$cycle_dir/retained-items.json" \
        --slurpfile service "$cycle_dir/service-lifecycle.json" '
        $trial[0] as $leg |
        $stats[0] as $stats |
        $memory[0] as $memory |
        $leg.cycles[$cycle] as $work |
        ($writes[0] | map([.name, .payload])) as $exact |
        select(.cycle == $cycle and $work.cycle == $cycle and $work.service_lifecycle == $service[0] and
              $service[0] == $leg.initial_service_lifecycle and
              .interval.status == "ok" and .interval.elapsed_s >= 32 and .allocation.status == "ok" and
              $stats.pre_cleanup.finished_monotonic <= $stats.post_cleanup.started_monotonic and
              $stats.post_cleanup.finished_monotonic <= .interval.sample_provenance[0].monotonic and
              .allocation.ended_monotonic <= $memory.started_monotonic and
              ($exact | length == $work.acknowledged_writes) and
              ($remaining[0] | length == 500) and
              (($exact | sort) == ($removed[0] | sort)) and
              ((($exact + $remaining[0]) | sort) == ($before[0] | sort))) |
        {cycle, receipt: $stats.driver_sha256, verified_operations: $work.successful_operations,
         writes: $work.acknowledged_writes, descriptors:.file_descriptors.total,
         allocation:.allocation.allocated_bytes, files:[.allocation.files[]|{device,inode}],
         footprint:.interval.steady_phys_footprint_bytes,
         guest_fs_before:$stats.pre_cleanup.guest_filesystem, guest_fs_after:$stats.post_cleanup.guest_filesystem,
         pg_before:$stats.pre_cleanup.postgres, pg_after:$stats.post_cleanup.postgres,
         guest_memory:$memory.meminfo_kib, ctrs_info:$memory.ctrs_info}
    ' "$cycle_dir/resource-observation.json"
done
