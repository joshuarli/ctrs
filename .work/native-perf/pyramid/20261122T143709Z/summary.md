# Bench run 20261122T143709Z

Source `123f29cadd0f`.
Ratios are ctrs/OrbStack paired medians; below 1 favors ctrs. Fewer than ten valid pairs
never yields a verdict; a completed one-pair run is not a performance result.

| Workload | Tier | Status | Seconds | Valid pairs | Rejected pairs | Verdicts |
| --- | --- | --- | ---: | ---: | ---: | --- |
| w6-build:cohort | scenario | ok | 1109.7 | 10 | 0 | build_rust_s non-inferior; build_zlib_s strict-win; peak_total_rss_kb loss; peak_phys_footprint_bytes loss; cpu_seconds_est incomplete |
| w7-buildx:cohort | scenario | ok | 653.8 | 10 | 0 | hyperfine_uncached_s strict-win; hyperfine_uncached_first_use_s strict-win; hyperfine_warm_s strict-win; hyperfine_warm_first_use_s strict-win; hyperfine_incr_s strict-win; hyperfine_incr_first_use_s strict-win; httpie_uncached_s strict-win; httpie_uncached_first_use_s strict-win; httpie_warm_s strict-win; httpie_warm_first_use_s strict-win; httpie_incr_s strict-win; httpie_incr_first_use_s strict-win; peak_total_rss_kb inconclusive; peak_phys_footprint_bytes inconclusive; cpu_seconds_est incomplete |

## w6-build:cohort `base-20261122T063709-0627`

- build_rust_s: 0.944 [0.932, 0.951], 10 pairs, non-inferior
- build_zlib_s: 0.524 [0.513, 0.643], 10 pairs, strict-win
- peak_total_rss_kb: 1.68 [1.5, 1.75], 10 pairs, loss
- peak_phys_footprint_bytes: 1.36 [1.18, 1.49], 10 pairs, loss
- cpu_seconds_est: 0.955 [0.945, 0.97], 10 pairs, incomplete

## w7-buildx:cohort `base-20261122T065539-5b0c`

- hyperfine_uncached_s: 0.886 [0.875, 0.893], 10 pairs, strict-win
- hyperfine_uncached_first_use_s: 0.114 [0.0901, 0.121], 10 pairs, strict-win
- hyperfine_warm_s: 0.416 [0.363, 0.422], 10 pairs, strict-win
- hyperfine_warm_first_use_s: 0.058 [0.057, 0.0613], 10 pairs, strict-win
- hyperfine_incr_s: 0.267 [0.259, 0.278], 10 pairs, strict-win
- hyperfine_incr_first_use_s: 0.0743 [0.0706, 0.0782], 10 pairs, strict-win
- httpie_uncached_s: 0.783 [0.771, 0.799], 10 pairs, strict-win
- httpie_uncached_first_use_s: 0.589 [0.574, 0.605], 10 pairs, strict-win
- httpie_warm_s: 0.417 [0.412, 0.426], 10 pairs, strict-win
- httpie_warm_first_use_s: 0.295 [0.29, 0.309], 10 pairs, strict-win
- httpie_incr_s: 0.308 [0.297, 0.329], 10 pairs, strict-win
- httpie_incr_first_use_s: 0.313 [0.302, 0.326], 10 pairs, strict-win
- peak_total_rss_kb: 1.18 [0.946, 1.48], 10 pairs, inconclusive
- peak_phys_footprint_bytes: 1.09 [0.922, 1.35], 10 pairs, inconclusive
- cpu_seconds_est: 0.794 [0.792, 0.796], 10 pairs, incomplete
