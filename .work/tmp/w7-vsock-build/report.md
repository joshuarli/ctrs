# Native performance report — descriptive pilot evidence

Pairing/statistics do not qualify assets, workload realism, binary provenance,
host isolation or a promotion. Each run/configuration is separate; histories
are never pooled. Ratios below 1 favor ctrs (throughput is inverted).
CIs bootstrap the paired median. Fewer than 10 valid pairs cannot establish a win.

Holdout records excluded from scoring: 0.
Noise-control records excluded from scoring: 0.

## W7 / warm / base-20261123T054723-5762

Host: `joshs-MacBook-Pro.local` (`arm64`); source: `f149ded3ed3787fcd6b4797da3489a5fd27f527c`.
Builder: `default`; parameters: `{"cold":false,"driver":"default","exact_runtime_receipts":true,"fixture_version":"w7-v5-offline-builds","httpie_wheel_lock_sha256":"321ffcf392383c35e0c3101516233a0e26c684a1a5749a967bbeea4e379d52ec","hyperfine_vendor_sha256":"46ac26bd0205449fff0f866be91cb730bd27ae05d4708964f5f2afc79c129e7e","resource_lane":"installed-default"}`.

| Engine | Trials | Correct | Failed | Server versions | Guest vCPUs |
| --- | ---: | ---: | ---: | --- | --- |
| ctrs | 7 | 7 | 0 | 0.0.0 | 9 |
| orbstack | 6 | 6 | 0 | 29.8.2 | 9 |

Rejected observations (visible, never successes):

- Pair 7: incomplete or mismatched pair.

| Metric | Valid pairs | Missing pairs | Median ratio | 95% CI | Assessment (pilot only) |
| --- | ---: | ---: | ---: | --- | --- |
| hyperfine_uncached_s | 6 | 0 | 0.8695 | [0.8543, 0.8881] | invalid |
| hyperfine_uncached_first_use_s | 6 | 0 | 0.0557 | [0.0504, 0.0735] | invalid |
| hyperfine_warm_s | 6 | 0 | 0.3461 | [0.2972, 0.3885] | invalid |
| hyperfine_warm_first_use_s | 6 | 0 | 0.0407 | [0.0404, 0.0432] | invalid |
| hyperfine_incr_s | 6 | 0 | 0.2723 | [0.2597, 0.2953] | invalid |
| hyperfine_incr_first_use_s | 6 | 0 | 0.0489 | [0.0466, 0.0499] | invalid |
| httpie_uncached_s | 6 | 0 | 0.7476 | [0.7414, 0.7861] | invalid |
| httpie_uncached_first_use_s | 6 | 0 | 0.5076 | [0.4701, 0.5136] | invalid |
| httpie_warm_s | 6 | 0 | 0.3741 | [0.3621, 0.4473] | invalid |
| httpie_warm_first_use_s | 6 | 0 | 0.2179 | [0.1926, 0.2309] | invalid |
| httpie_incr_s | 6 | 0 | 0.3148 | [0.3043, 0.3737] | invalid |
| httpie_incr_first_use_s | 6 | 0 | 0.2287 | [0.2238, 0.2355] | invalid |
| peak_total_rss_kb | 6 | 0 | 0.5465 | [0.3434, 0.6909] | invalid |
| peak_phys_footprint_bytes | 6 | 0 | 0.3743 | [0.2504, 0.4522] | invalid |
| cpu_seconds_est | 6 | 0 | 0.5134 | [0.5098, 0.5212] | invalid |

