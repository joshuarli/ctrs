# Bench run 20261122T161048Z

Source `7eb4859b2568`.
Ratios are paired cost medians. Below 1 favors ctrs in cross-engine runs and the
candidate in same-engine runs. A verdict requires at least ten valid pairs.

| Workload | Tier | Status | Seconds | Valid pairs | Rejected pairs | Verdicts |
| --- | --- | --- | ---: | ---: | ---: | --- |
| w2-api:cohort | scenario | ok | 802.0 | 10 | 0 | rps strict-win; p50_ms strict-win; p95_ms strict-win; p99_ms strict-win; cpu_seconds_per_success loss; peak_total_rss_kb strict-win; peak_phys_footprint_bytes strict-win |
| w14-idle-resume:cohort | scenario | ok | 719.0 | 10 | 0 | latency_p50_ms loss; latency_p95_ms inconclusive; latency_p99_ms inconclusive; cleanup_latency_ms strict-win; successes non-inferior; peak_total_rss_kb strict-win; peak_phys_footprint_bytes strict-win; cpu_seconds_est incomplete |
| w6-build:memory6144 | scenario | ok | 1048.6 | 10 | 0 | build_rust_s non-inferior; build_zlib_s non-inferior; peak_total_rss_kb non-inferior; peak_phys_footprint_bytes non-inferior; cpu_seconds_est incomplete |

## w2-api:cohort `base-20261122T081048-91d4`

- rps: 0.746 [0.737, 0.755], 10 pairs, strict-win
- p50_ms: 0.748 [0.741, 0.755], 10 pairs, strict-win
- p95_ms: 0.672 [0.658, 0.682], 10 pairs, strict-win
- p99_ms: 0.612 [0.598, 0.633], 10 pairs, strict-win
- cpu_seconds_per_success: 1.25 [1.23, 1.26], 10 pairs, loss
- peak_total_rss_kb: 0.267 [0.257, 0.272], 10 pairs, strict-win
- peak_phys_footprint_bytes: 0.313 [0.302, 0.328], 10 pairs, strict-win

## w14-idle-resume:cohort `base-20261122T082410-0094`

- latency_p50_ms: 1.13 [1.06, 1.47], 10 pairs, loss
- latency_p95_ms: 0.964 [0.908, 1.26], 10 pairs, inconclusive
- latency_p99_ms: 0.942 [0.906, 1.26], 10 pairs, inconclusive
- cleanup_latency_ms: 0.353 [0.262, 0.545], 10 pairs, strict-win
- successes: 1 [1, 1], 10 pairs, non-inferior
- peak_total_rss_kb: 0.229 [0.223, 0.232], 10 pairs, strict-win
- peak_phys_footprint_bytes: 0.317 [0.303, 0.326], 10 pairs, strict-win
- cpu_seconds_est: 0.184 [0.16, 0.198], 10 pairs, incomplete

## w6-build:memory6144 `base-20261122T083610-c7a4`

- build_rust_s: 0.998 [0.99, 1], 10 pairs, non-inferior
- build_zlib_s: 1.02 [0.99, 1.03], 10 pairs, non-inferior
- peak_total_rss_kb: 0.756 [0.745, 0.982], 10 pairs, non-inferior
- peak_phys_footprint_bytes: 0.754 [0.751, 0.973], 10 pairs, non-inferior
- cpu_seconds_est: 0.999 [0.991, 1.02], 10 pairs, incomplete
