# Native performance report — descriptive pilot evidence

Pairing/statistics do not qualify assets, workload realism, binary provenance,
host isolation or a promotion. Each run/configuration is separate; histories
are never pooled. Ratios below 1 favor ctrs (throughput is inverted).
CIs bootstrap the paired median. Fewer than 10 valid pairs cannot establish a win.

Holdout records excluded from scoring: 0.
Noise-control records excluded from scoring: 0.

## W5 / warm / w5-confirmation-2fe3db15

Host: `joshs-MacBook-Pro.local` (`arm64`); source: `965f82058ad439f541af87d389df1c804bcfb766`.
Builder: `default`; parameters: `{"cold":false,"fixture_version":"w5-v3-marked-receipts","iters":60,"resource_lane":"installed-default"}`.

| Engine | Trials | Correct | Failed | Server versions | Guest vCPUs |
| --- | ---: | ---: | ---: | --- | --- |
| ctrs | 10 | 10 | 0 | 0.0.0 | 9 |
| orbstack | 10 | 10 | 0 | 29.8.2 | 9 |

| Metric | Valid pairs | Missing pairs | Median ratio | 95% CI | Assessment (pilot only) |
| --- | ---: | ---: | ---: | --- | --- |
| bind_edit_to_result_median_s | 10 | 0 | 0.9691 | [0.9647, 0.9732] | non-inferior |
| volume_edit_to_result_median_s | 10 | 0 | 0.9750 | [0.9715, 0.9824] | non-inferior |
| bind_setup_s | 10 | 0 | 0.4664 | [0.4563, 0.4749] | strict-win |
| volume_setup_s | 10 | 0 | 0.2492 | [0.2441, 0.2586] | strict-win |
| bind_cpu_seconds_per_edit | 10 | 0 | 0.9667 | [0.9463, 0.9779] | non-inferior |
| bind_peak_phys_footprint_bytes | 10 | 0 | 0.0892 | [0.0878, 0.0901] | strict-win |
| volume_cpu_seconds_per_edit | 10 | 0 | 0.8478 | [0.8431, 0.8619] | strict-win |
| volume_peak_phys_footprint_bytes | 10 | 0 | 0.0895 | [0.0884, 0.0904] | strict-win |
| bind_edit_to_result_p95_s | 10 | 0 | 0.9460 | [0.9392, 0.9603] | non-inferior |
| volume_edit_to_result_p95_s | 10 | 0 | 0.9907 | [0.9822, 0.9967] | non-inferior |

