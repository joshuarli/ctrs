# Native performance report — descriptive pilot evidence

Pairing/statistics do not qualify assets, workload realism, binary provenance,
host isolation or a promotion. Each run/configuration is separate; histories
are never pooled. Ratios below 1 favor ctrs (throughput is inverted).
CIs bootstrap the paired median. Fewer than 10 valid pairs cannot establish a win.

Holdout records excluded from scoring: 0.
Noise-control records excluded from scoring: 0.

## W4 / warm / w4-confirmation-2ce01ca3

Host: `joshs-MacBook-Pro.local` (`arm64`); source: `29fa508e7c1a2cd61077b7fc2874a4c6ea529380`.
Builder: `default`; parameters: `{"cleanup_command":null,"cold":false,"fixture_version":"w4-v4-boot-clock","image_ref":null,"pinned_pipeline_inputs":true,"queue_interruption":null,"redis_ref":"redis@sha256:7f7d30b7fdd09467bac58198a1f166dd69789d348d4fe859cccb20e0cf287fbe","resource_lane":"installed-default","workers":[1,4,16]}`.

| Engine | Trials | Correct | Failed | Server versions | Guest vCPUs |
| --- | ---: | ---: | ---: | --- | --- |
| ctrs | 10 | 10 | 0 | 0.0.0 | 9 |
| orbstack | 10 | 10 | 0 | 29.8.2 | 9 |

| Metric | Valid pairs | Missing pairs | Median ratio | 95% CI | Assessment (pilot only) |
| --- | ---: | ---: | ---: | --- | --- |
| workers_1_s | 10 | 0 | 0.6137 | [0.6055, 0.6200] | strict-win |
| queue_p95_ms_at_1 | 10 | 0 | 0.6535 | [0.6502, 0.6621] | strict-win |
| queue_p99_ms_at_1 | 10 | 0 | 0.6539 | [0.6509, 0.6623] | strict-win |
| workers_4_s | 10 | 0 | 0.4465 | [0.4278, 0.4501] | strict-win |
| queue_p95_ms_at_4 | 10 | 0 | 0.5255 | [0.4999, 0.5452] | strict-win |
| queue_p99_ms_at_4 | 10 | 0 | 0.5295 | [0.5038, 0.5480] | strict-win |
| workers_16_s | 10 | 0 | 0.2858 | [0.2624, 0.2998] | strict-win |
| queue_p95_ms_at_16 | 10 | 0 | 0.2950 | [0.2707, 0.3196] | strict-win |
| queue_p99_ms_at_16 | 10 | 0 | 0.2964 | [0.2721, 0.3205] | strict-win |
| workers_1_cpu_seconds_per_job | 10 | 0 | 0.6269 | [0.5861, 0.6509] | strict-win |
| workers_1_peak_phys_footprint_bytes | 10 | 0 | 0.0608 | [0.0443, 0.0615] | strict-win |
| workers_4_cpu_seconds_per_job | 10 | 0 | 0.6373 | [0.6211, 0.6507] | strict-win |
| workers_4_peak_phys_footprint_bytes | 10 | 0 | 0.0604 | [0.0490, 0.0611] | strict-win |
| workers_16_cpu_seconds_per_job | 10 | 0 | 0.5899 | [0.5760, 0.6051] | strict-win |
| workers_16_peak_phys_footprint_bytes | 10 | 0 | 0.0596 | [0.0555, 0.0602] | strict-win |
| peak_total_rss_kb | 10 | 0 | 0.0803 | [0.0693, 0.0838] | strict-win |
| peak_phys_footprint_bytes | 10 | 0 | 0.0596 | [0.0555, 0.0602] | strict-win |
| cpu_seconds_est | 10 | 0 | 0.5813 | [0.5696, 0.5850] | strict-win |

