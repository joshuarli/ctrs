# Bench run 20261122T153402Z

Source `62788980dd39`.
Ratios are ctrs/OrbStack paired medians; below 1 favors ctrs. Fewer than ten valid pairs
never yields a verdict; a completed one-pair run is not a performance result.

| Workload | Tier | Status | Seconds | Valid pairs | Rejected pairs | Verdicts |
| --- | --- | --- | ---: | ---: | ---: | --- |
| w13-overlap:cohort | scenario | ok | 1980.5 | 10 | 0 | w2_latency_p50_ms non-inferior; w2_latency_p99_ms inconclusive; w2_rps inconclusive; transfer_goodput_bytes_per_second inconclusive; overlap_fraction non-inferior; peak_total_rss_kb strict-win; peak_phys_footprint_bytes strict-win; cpu_seconds_est loss |

## w13-overlap:cohort `base-20261122T073402-7351`

- w2_latency_p50_ms: 0.975 [0.933, 1], 10 pairs, non-inferior
- w2_latency_p99_ms: 0.877 [0.824, 1.04], 10 pairs, inconclusive
- w2_rps: 0.993 [0.941, 1.04], 10 pairs, inconclusive
- transfer_goodput_bytes_per_second: 1.04 [0.963, 1.07], 10 pairs, inconclusive
- overlap_fraction: 1 [1, 1], 10 pairs, non-inferior
- peak_total_rss_kb: 0.671 [0.572, 0.737], 10 pairs, strict-win
- peak_phys_footprint_bytes: 0.748 [0.653, 0.782], 10 pairs, strict-win
- cpu_seconds_est: 1.1 [1.05, 1.16], 10 pairs, loss
