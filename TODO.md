Prefix: CTRS
Next: 259

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** `bench/native/pyramid.py` (macOS `w1-stack`); [native performance roadmap](docs/roadmap.md#campaign-native-performance)
- **Problem:** Edit and W1 Change preflight passed, but `perf-gate-ready` returned 75 on the busy host. The recorded W1 `:cohort` run exercises the Scenario tier. A qualified W1 Change run is still unrecorded, and the owner paused performance measurements on 2026-12-05.
- **Recommendation:** When the owner reopens performance work, run `python3.14 bench/native/pyramid.py run --tier change --name w1-stack` with a passing `perf-gate-ready` check before and immediately after the run. Close when the run and both gate checks pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-248 · P3 · buildx --load from a docker-container builder fails after a long layer export

- **Area:** engine · build
- **Where:** image load path used by docker buildx --load (docker-container driver) on threadripper, ctrs release-772088ff
- **Problem:** On threadripper (load 100-190), `docker buildx build --builder <docker-container builder, cpu-quota 8 CPUs> --load` failed three times at the final step with `ERROR: no active session for <id>: context deadline exceeded` after `exporting layers` took 92 s, 340 s and 925 s (laputa-systems/stuff docker/musl build-graviola-native stage, about 3 GB; laputa-systems/asterinas osdk-final, about 4 GB), every build step having succeeded. The same osdk-final build with --load through the default ctrs builder on m1-max loaded normally. Whether the session expires in the buildx client or the load stream into ctrs stalls is not yet established.
- **Recommendation:** Reproduce with a multi-GB image through a docker-container builder on a Linux host, compare with Docker Engine on the same host, and fix the load path (or document the limit) so --load succeeds; acceptance: an e2e case loads a 4 GB image from a docker-container builder. An unqualified hypothesis is parked on branch `fix/ctrs-248-load-session`; see the [D2 checkpoint](docs/roadmap.md#d2-long-linux-buildx-load-checkpoint).
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-150 · P4 · Client TLS diagnostics differ for macOS platform errors and direct non-TLS replies

- **Area:** client · registry
- **Where:** `crates/ctrs-image/src/http_client.rs` (`send`, `handshake`, `classify_tls`); `crates/ctrs/src/docker_client/registry_client.rs` (TLS error formatting)
- **Problem:** C12 matched Go for webpki-verified failures and proxied non-TLS replies, and CTRS-150 closed the direct non-TLS reply (a second handshake reads its first bytes). Some macOS platform-verifier failures (a name mismatch, a chain Security.framework rejects other than as `errSecNotTrusted`) still lack Go-compatible details. Only macOS can reproduce them, so they stay unproven and unfixed.
- **Recommendation:** When the owner's macOS laptop is connected, use smolith's verifier to match Docker's remaining platform errors. Keep the existing decision against a direct `h12tiny-tls-system` dependency.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-178 · P4 · Qualify target IDs across upgrades

The API uses Docker target IDs and accepts legacy config IDs. During release qualification, load the same Docker 29.9.0 `alpine:3.22` archive on both engines. Compare image and container inspect, list, history and ancestor filtering. The recorded target starts with `49340b346798` and the previous config ID with `812e99317af7`. Check that both still resolve on ctrs. Start each engine version against records written by the other and verify the [record fallback](docs/compatibility.md).
