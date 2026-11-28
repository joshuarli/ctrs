# Bench run 20261122T171635Z

Source `c26aaac95708`.
Ratios are paired cost medians. Below 1 favors ctrs in cross-engine runs and the
candidate in same-engine runs. A verdict requires at least ten valid pairs.

| Workload | Tier | Status | Seconds | Valid pairs | Rejected pairs | Verdicts |
| --- | --- | --- | ---: | ---: | ---: | --- |
| w2-container-to-container-fixed-work-c8:cohort | scenario | ok | 865.7 | 10 | 0 | rps strict-win; p50_ms strict-win; p95_ms strict-win; p99_ms strict-win; cpu_seconds_per_success loss; peak_total_rss_kb strict-win; peak_phys_footprint_bytes strict-win |
| w2-published-port-fixed-offered-rate:cohort | scenario | failed | 125.0 | 0 | 2 | rps failed; p50_ms failed; p95_ms failed; p99_ms failed; cpu_seconds_per_success failed; peak_total_rss_kb failed; peak_phys_footprint_bytes failed |
| w2-container-to-container-fixed-offered-rate:cohort | scenario | failed | 126.2 | 0 | 2 | rps failed; p50_ms failed; p95_ms failed; p99_ms failed; cpu_seconds_per_success failed; peak_total_rss_kb failed; peak_phys_footprint_bytes failed |

## w2-container-to-container-fixed-work-c8:cohort `base-20261122T091635-df7a`

- rps: 0.581 [0.576, 0.59], 10 pairs, strict-win
- p50_ms: 0.595 [0.591, 0.608], 10 pairs, strict-win
- p95_ms: 0.479 [0.473, 0.484], 10 pairs, strict-win
- p99_ms: 0.454 [0.444, 0.459], 10 pairs, strict-win
- cpu_seconds_per_success: 1.13 [1.12, 1.14], 10 pairs, loss
- peak_total_rss_kb: 0.373 [0.337, 0.381], 10 pairs, strict-win
- peak_phys_footprint_bytes: 0.443 [0.412, 0.463], 10 pairs, strict-win

## w2-published-port-fixed-offered-rate:cohort `base-20261122T093101-7063`

- rejected pair 1: failed correctness or validation
- rejected pair 2: failed correctness or validation

## w2-container-to-container-fixed-offered-rate:cohort `base-20261122T093306-1b10`

- rejected pair 1: failed correctness or validation
- rejected pair 2: failed correctness or validation
