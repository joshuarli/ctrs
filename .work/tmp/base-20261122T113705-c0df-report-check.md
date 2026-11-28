# Native performance report — descriptive pilot evidence

Pairing/statistics do not qualify assets, workload realism, binary provenance,
host isolation or a promotion. Each run/configuration is separate; histories
are never pooled. Ratios below 1 favor ctrs (throughput is inverted).
CIs bootstrap the paired median. Fewer than 10 valid pairs cannot establish a win.

Holdout records excluded from scoring: 0.
Noise-control records excluded from scoring: 0.

## W12 / warm / base-20261122T113705-c0df

Host: `joshs-MacBook-Pro.local` (`arm64`); source: `fa72716f7599aff7c3ee7231c1188b1a17a5f200`.
Builder: `default`; parameters: `{"cold":false,"layout":"full-bind","resource_lane":"installed-default","timing_revision":2}`.

| Engine | Trials | Correct | Failed | Server versions | Guest vCPUs |
| --- | ---: | ---: | ---: | --- | --- |
| ctrs | 10 | 10 | 0 | 0.0.0 | 9 |
| orbstack | 10 | 10 | 0 | 29.8.2 | 9 |

| Metric | Valid pairs | Missing pairs | Median ratio | 95% CI | Assessment (pilot only) |
| --- | ---: | ---: | ---: | --- | --- |
| workflow_seconds | 10 | 0 | 1.2999 | [1.2883, 1.3223] | loss |
| install_seconds | 10 | 0 | 2.1055 | [2.0701, 2.1621] | loss |
| build_seconds | 10 | 0 | 1.1259 | [1.1208, 1.1352] | loss |
| typecheck_seconds | 10 | 0 | 1.0120 | [1.0005, 1.0177] | non-inferior |
| test_discovery_seconds | 10 | 0 | 2.5178 | [2.4545, 3.2113] | loss |
| warm_rebuild_seconds | 10 | 0 | 1.0902 | [1.0814, 1.0978] | loss |
| multi_file_change_seconds | 10 | 0 | 1.0611 | [1.0520, 1.0696] | loss |
| branch_switch_seconds | 10 | 0 | 1.0686 | [1.0627, 1.0769] | loss |
| install_verification_seconds | 10 | 0 | 4.1610 | [4.0605, 4.5087] | loss |
| peak_total_rss_kb | 10 | 0 | 0.3768 | [0.3606, 0.4090] | strict-win |
| peak_phys_footprint_bytes | 10 | 0 | 0.3606 | [0.3455, 0.3871] | strict-win |
| cpu_seconds_est | 10 | 0 | 1.1630 | [1.1593, 1.1725] | loss |

