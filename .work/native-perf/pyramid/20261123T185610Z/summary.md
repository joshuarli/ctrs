# Bench run 20261123T185610Z

Source `16bc9650ed16` (dirty tree).
Ratios are paired cost medians. Below 1 favors ctrs in cross-engine runs and the
candidate in same-engine runs. A verdict requires at least ten valid pairs.

| Workload | Tier | Status | Seconds | Valid pairs | Rejected pairs | Verdicts |
| --- | --- | --- | ---: | ---: | ---: | --- |
| w1-stack:cohort | scenario | ok | 223.5 | 10 | 0 | wall_seconds strict-win; time_to_health_s strict-win; time_to_roundtrip_s strict-win; db_restart_to_verified_s strict-win; peak_total_rss_kb strict-win; peak_phys_footprint_bytes strict-win; cpu_seconds_est incomplete |
| w6-build:cohort | scenario | ok | 1108.0 | 10 | 0 | build_rust_s strict-win; build_zlib_s strict-win; peak_total_rss_kb strict-win; peak_phys_footprint_bytes strict-win; cpu_seconds_est incomplete |
| w7-buildx:cohort | scenario | ok | 827.4 | 10 | 0 | hyperfine_uncached_s strict-win; hyperfine_uncached_first_use_s strict-win; hyperfine_warm_s strict-win; hyperfine_warm_first_use_s strict-win; hyperfine_incr_s strict-win; hyperfine_incr_first_use_s strict-win; httpie_uncached_s strict-win; httpie_uncached_first_use_s strict-win; httpie_warm_s strict-win; httpie_warm_first_use_s strict-win; httpie_incr_s strict-win; httpie_incr_first_use_s strict-win; peak_total_rss_kb strict-win; peak_phys_footprint_bytes strict-win; cpu_seconds_est incomplete |
| w8-pull-installed-default:cohort | scenario | ok | 1233.5 | 10 | 0 | pull_to_health_s strict-win; cpu_seconds_est incomplete; peak_phys_footprint_bytes strict-win |

## w1-stack:cohort `base-20261123T105610-7ad5`

- wall_seconds: 0.857 [0.823, 0.865], 10 pairs, strict-win
- time_to_health_s: 0.894 [0.855, 0.916], 10 pairs, strict-win
- time_to_roundtrip_s: 0.894 [0.855, 0.916], 10 pairs, strict-win
- db_restart_to_verified_s: 0.705 [0.675, 0.712], 10 pairs, strict-win
- peak_total_rss_kb: 0.27 [0.267, 0.272], 10 pairs, strict-win
- peak_phys_footprint_bytes: 0.167 [0.166, 0.168], 10 pairs, strict-win
- cpu_seconds_est: 0.412 [0.378, 0.425], 10 pairs, incomplete

## w6-build:cohort `base-20261123T105954-4112`

- build_rust_s: 0.919 [0.898, 0.936], 10 pairs, strict-win
- build_zlib_s: 0.476 [0.47, 0.585], 10 pairs, strict-win
- peak_total_rss_kb: 0.7 [0.624, 0.717], 10 pairs, strict-win
- peak_phys_footprint_bytes: 0.402 [0.363, 0.412], 10 pairs, strict-win
- cpu_seconds_est: 0.858 [0.853, 0.869], 10 pairs, incomplete

## w7-buildx:cohort `base-20261123T111822-1e50`

- hyperfine_uncached_s: 0.869 [0.858, 0.877], 10 pairs, strict-win
- hyperfine_uncached_first_use_s: 0.0632 [0.0508, 0.069], 10 pairs, strict-win
- hyperfine_warm_s: 0.382 [0.359, 0.433], 10 pairs, strict-win
- hyperfine_warm_first_use_s: 0.041 [0.0393, 0.0456], 10 pairs, strict-win
- hyperfine_incr_s: 0.295 [0.287, 0.308], 10 pairs, strict-win
- hyperfine_incr_first_use_s: 0.0488 [0.0474, 0.0494], 10 pairs, strict-win
- httpie_uncached_s: 0.738 [0.725, 0.746], 10 pairs, strict-win
- httpie_uncached_first_use_s: 0.441 [0.429, 0.456], 10 pairs, strict-win
- httpie_warm_s: 0.387 [0.329, 0.4], 10 pairs, strict-win
- httpie_warm_first_use_s: 0.22 [0.217, 0.229], 10 pairs, strict-win
- httpie_incr_s: 0.324 [0.315, 0.331], 10 pairs, strict-win
- httpie_incr_first_use_s: 0.225 [0.218, 0.234], 10 pairs, strict-win
- peak_total_rss_kb: 0.738 [0.566, 0.807], 10 pairs, strict-win
- peak_phys_footprint_bytes: 0.452 [0.371, 0.463], 10 pairs, strict-win
- cpu_seconds_est: 0.512 [0.504, 0.518], 10 pairs, incomplete

## w8-pull-installed-default:cohort `w8-paired-f095671144de`

- pull_to_health_s: 0.389 [0.368, 0.4], 10 pairs, strict-win
- cpu_seconds_est: 0.137 [0.132, 0.158], 10 pairs, incomplete
- peak_phys_footprint_bytes: 0.197 [0.194, 0.2], 10 pairs, strict-win
