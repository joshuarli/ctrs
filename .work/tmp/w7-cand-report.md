# Native candidate report — one engine, current vs candidate configuration

Ratios are candidate (slot b) / current (slot a); below 1 favors the
candidate. They cannot support any ctrs-vs-OrbStack claim.


## W7 / warm / base-20261123T093409-2133

Host: `joshs-MacBook-Pro.local` (`arm64`); source: `c5679929350c077e67e5bd21a13bf0ee2243a344`.
Parameters: `{"cold":false,"driver":"default","exact_runtime_receipts":true,"fixture_version":"w7-v5-offline-builds","httpie_wheel_lock_sha256":"321ffcf392383c35e0c3101516233a0e26c684a1a5749a967bbeea4e379d52ec","hyperfine_vendor_sha256":"46ac26bd0205449fff0f866be91cb730bd27ae05d4708964f5f2afc79c129e7e","resource_lane":"installed-default"}`.
Candidate: `{"CTRS_GUEST_DIR":"/Users/josh/d/ctrs/.work/wt/vsock-rebase/guest/out"}`.

| Slot | Trials | Correct | Failed | Server versions |
| --- | ---: | ---: | ---: | --- |
| b | 10 | 10 | 0 | 0.0.0 |
| a | 10 | 10 | 0 | 0.0.0 |

| Metric | Valid pairs | Missing pairs | Median ratio | 95% CI | Assessment (candidate/current) |
| --- | ---: | ---: | ---: | --- | --- |
| hyperfine_uncached_s | 10 | 0 | 1.0029 | [0.9937, 1.0066] | non-inferior |
| hyperfine_uncached_first_use_s | 10 | 0 | 1.0096 | [0.9879, 1.0470] | inconclusive |
| hyperfine_warm_s | 10 | 0 | 0.9626 | [0.9252, 1.0096] | non-inferior |
| hyperfine_warm_first_use_s | 10 | 0 | 0.9885 | [0.9546, 1.0049] | non-inferior |
| hyperfine_incr_s | 10 | 0 | 0.9716 | [0.9315, 1.0061] | non-inferior |
| hyperfine_incr_first_use_s | 10 | 0 | 0.9810 | [0.9508, 1.0277] | non-inferior |
| httpie_uncached_s | 10 | 0 | 1.0027 | [0.9979, 1.0099] | non-inferior |
| httpie_uncached_first_use_s | 10 | 0 | 0.9937 | [0.9785, 1.0050] | non-inferior |
| httpie_warm_s | 10 | 0 | 0.9813 | [0.9528, 1.0236] | non-inferior |
| httpie_warm_first_use_s | 10 | 0 | 1.0005 | [0.9956, 1.0099] | non-inferior |
| httpie_incr_s | 10 | 0 | 0.9888 | [0.9747, 1.0072] | non-inferior |
| httpie_incr_first_use_s | 10 | 0 | 1.0085 | [0.9940, 1.0173] | non-inferior |
| peak_total_rss_kb | 10 | 0 | 1.0057 | [0.9943, 1.0212] | non-inferior |
| peak_phys_footprint_bytes | 10 | 0 | 1.0074 | [0.9930, 1.0170] | non-inferior |
| cpu_seconds_est | 10 | 0 | 1.0032 | [0.9909, 1.0113] | incomplete |

- cpu_seconds_est: 10 slot trials have incomplete CPU accounting.
