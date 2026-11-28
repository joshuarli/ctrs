# Native performance report — descriptive pilot evidence

Pairing/statistics do not qualify assets, workload realism, binary provenance,
host isolation or a promotion. Each run/configuration is separate; histories
are never pooled. Ratios below 1 favor ctrs (throughput is inverted).
CIs bootstrap the paired median. Fewer than 10 valid pairs cannot establish a win.

Holdout records excluded from scoring: 0.
Noise-control records excluded from scoring: 0.

## W9 / warm / w9-confirmation-c30e65e8

Host: `joshs-MacBook-Pro.local` (`arm64`); source: `f246d014fa7f2f0078cb3dd97ccdc242d89f1556`.
Builder: `default`; parameters: `{"cold":false,"concurrency_levels":[1,4,8,16],"fixture_version":"w9-v3-marked-completion","image_ref":"127.0.0.1:49419/np-v6/marked@sha256:b8487195de6f36e757c2eb7331d80333c4bd98435e7650bb5df00760f3b328b7","resource_lane":"installed-default"}`.

| Engine | Trials | Correct | Failed | Server versions | Guest vCPUs |
| --- | ---: | ---: | ---: | --- | --- |
| ctrs | 10 | 10 | 0 | 0.0.0 | 9 |
| orbstack | 10 | 10 | 0 | 29.8.2 | 9 |

| Metric | Valid pairs | Missing pairs | Median ratio | 95% CI | Assessment (pilot only) |
| --- | ---: | ---: | ---: | --- | --- |
| fixed16_at_1_s | 10 | 0 | 0.3794 | [0.3733, 0.3848] | strict-win |
| successful_jobs_per_minute_at_1 | 10 | 0 | 0.3794 | [0.3733, 0.3848] | strict-win |
| job_completion_p95_ms_at_1 | 10 | 0 | 0.3794 | [0.3733, 0.3848] | strict-win |
| fixed16_at_4_s | 10 | 0 | 0.2347 | [0.2265, 0.2374] | strict-win |
| successful_jobs_per_minute_at_4 | 10 | 0 | 0.2347 | [0.2265, 0.2374] | strict-win |
| job_completion_p95_ms_at_4 | 10 | 0 | 0.2347 | [0.2265, 0.2373] | strict-win |
| fixed16_at_8_s | 10 | 0 | 0.1888 | [0.1833, 0.2015] | strict-win |
| successful_jobs_per_minute_at_8 | 10 | 0 | 0.1888 | [0.1833, 0.2015] | strict-win |
| job_completion_p95_ms_at_8 | 10 | 0 | 0.1887 | [0.1833, 0.2014] | strict-win |
| fixed16_at_16_s | 10 | 0 | 0.2062 | [0.1960, 0.2140] | strict-win |
| successful_jobs_per_minute_at_16 | 10 | 0 | 0.2062 | [0.1960, 0.2140] | strict-win |
| job_completion_p95_ms_at_16 | 10 | 0 | 0.2061 | [0.1960, 0.2139] | strict-win |
| jobs_at_1_cpu_seconds_per_job | 10 | 0 | 0.3869 | [0.3819, 0.3905] | strict-win |
| jobs_at_1_peak_phys_footprint_bytes | 10 | 0 | 0.0815 | [0.0633, 0.0833] | strict-win |
| jobs_at_4_cpu_seconds_per_job | 10 | 0 | 0.3999 | [0.3926, 0.4103] | strict-win |
| jobs_at_4_peak_phys_footprint_bytes | 10 | 0 | 0.0819 | [0.0702, 0.0827] | strict-win |
| jobs_at_8_cpu_seconds_per_job | 10 | 0 | 0.4437 | [0.4310, 0.4522] | strict-win |
| jobs_at_8_peak_phys_footprint_bytes | 10 | 0 | 0.0810 | [0.0744, 0.0822] | strict-win |
| jobs_at_16_cpu_seconds_per_job | 10 | 0 | 0.4845 | [0.4655, 0.4937] | strict-win |
| jobs_at_16_peak_phys_footprint_bytes | 10 | 0 | 0.0811 | [0.0795, 0.0822] | strict-win |
| peak_total_rss_kb | 10 | 0 | 0.0949 | [0.0900, 0.1002] | strict-win |
| peak_phys_footprint_bytes | 10 | 0 | 0.0808 | [0.0780, 0.0820] | strict-win |
| cpu_seconds_est | 10 | 0 | 0.3797 | [0.3569, 0.4204] | strict-win |

