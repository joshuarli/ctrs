# Native candidate report — one engine, current vs candidate configuration

Ratios are candidate (slot b) / current (slot a); below 1 favors the
candidate. They cannot support any ctrs-vs-OrbStack claim.


## W6 / warm / base-20261123T094441-1c01

Host: `joshs-MacBook-Pro.local` (`arm64`); source: `c5679929350c077e67e5bd21a13bf0ee2243a344`.
Parameters: `{"build_cache":"uncached","cold":false,"driver":"default","fixture_version":"w6-v2-compile-cache","resource_lane":"installed-default"}`.
Candidate: `{"CTRS_GUEST_DIR":"/Users/josh/d/ctrs/.work/wt/vsock-rebase/guest/out"}`.

| Slot | Trials | Correct | Failed | Server versions |
| --- | ---: | ---: | ---: | --- |
| b | 10 | 10 | 0 | 0.0.0 |
| a | 10 | 10 | 0 | 0.0.0 |

| Metric | Valid pairs | Missing pairs | Median ratio | 95% CI | Assessment (candidate/current) |
| --- | ---: | ---: | ---: | --- | --- |
| build_rust_s | 10 | 0 | 1.0016 | [0.9931, 1.0067] | non-inferior |
| build_zlib_s | 10 | 0 | 0.9942 | [0.9162, 1.0194] | non-inferior |
| peak_total_rss_kb | 10 | 0 | 1.0005 | [0.9972, 1.0022] | non-inferior |
| peak_phys_footprint_bytes | 10 | 0 | 1.0000 | [0.9999, 1.0027] | non-inferior |
| cpu_seconds_est | 10 | 0 | 1.0013 | [0.9927, 1.0142] | incomplete |

- cpu_seconds_est: 10 slot trials have incomplete CPU accounting.
