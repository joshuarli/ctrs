Prefix: CTRS
Next: 254

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** `bench/native/pyramid.py` (macOS `w1-stack`); [native performance roadmap](docs/roadmap.md#campaign-native-performance)
- **Problem:** Edit and W1 Change preflight passed, but `perf-gate-ready` returned 75 on the busy host. The recorded W1 `:cohort` run exercises the Scenario tier. A qualified W1 Change run is still unrecorded, and the owner paused performance measurements on 2026-12-05.
- **Recommendation:** When the owner reopens performance work, run `python3.14 bench/native/pyramid.py run --tier change --name w1-stack` with a passing `perf-gate-ready` check before and immediately after the run. Close when the run and both gate checks pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-191 · P3 · Stream a large layer into the guest while it downloads

- **Area:** perf · pull
- **Where:** `crates/ctrs/src/daemon/api.rs` (`run_pull`), `crates/ctrs/src/daemon/engine.rs` (`unpack_downloads`), `crates/ctrs-init/src/linux/agent.rs` (`LayerBegin` and `LayerFetch`)
- **Problem:** Pulls already overlap guest unpacking of completed layers with downloads of other layers. A single large layer still has to finish downloading before its guest unpack can start. In D24's historical `postgres:17-alpine` result, pulls took about 700–900 ms and the layer download took about 230 ms.
- **Recommendation:** When performance work resumes, design an install stream that overlaps download and unpack within a layer. Coordinate any wire change with CTRS-140 (CTRS-175's `Output` stamp is additive and landed), and compare against a paired baseline on the same host.
- **Fix with:** architect
- **Effort:** M

### CTRS-248 · P3 · buildx --load from a docker-container builder fails after a long layer export

- **Area:** engine · build
- **Where:** image load path used by docker buildx --load (docker-container driver) on threadripper, ctrs release-772088ff
- **Problem:** On threadripper (load 100-190), `docker buildx build --builder <docker-container builder, cpu-quota 8 CPUs> --load` failed three times at the final step with `ERROR: no active session for <id>: context deadline exceeded` after `exporting layers` took 92 s, 340 s and 925 s (laputa-systems/stuff docker/musl build-graviola-native stage, about 3 GB; laputa-systems/asterinas osdk-final, about 4 GB), every build step having succeeded. The same osdk-final build with --load through the default ctrs builder on m1-max loaded normally. Whether the session expires in the buildx client or the load stream into ctrs stalls is not yet established.
- **Recommendation:** Reproduce with a multi-GB image through a docker-container builder on a Linux host, compare with Docker Engine on the same host, and fix the load path (or document the limit) so --load succeeds; acceptance: an e2e case loads a 4 GB image from a docker-container builder. An unqualified hypothesis is parked on branch `fix/ctrs-248-load-session`; see the [D2 checkpoint](docs/roadmap.md#d2-long-linux-buildx-load-checkpoint).
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-140 · P4 · Build context upload ~16% slower through buildctl dial-stdio

- **Area:** perf · builder
- **Where:** `crates/ctrs/src/daemon/builder.rs` (`dial`)
- **Problem:** CTRS-132 moved buildkitd off TCP; the engine now reaches it by exec of buildctl dial-stdio, and a fresh 256 MiB context upload takes a median 3.27 s against 2.81 s (3 runs, loaded host, indicative).
- **Recommendation:** When performance work resumes, measure a guest relay from vsock to the builder's Unix socket against the current route. Coordinate the relay's wire change with the next protocol bump.
- **Fix with:** make-it-fast
- **Effort:** M

### CTRS-150 · P4 · Client TLS diagnostics differ for macOS platform errors and direct non-TLS replies

- **Area:** client · registry
- **Where:** `crates/ctrs-image/src/http_client.rs` (`send`, `handshake`, `classify_tls`); `crates/ctrs/src/docker_client/registry_client.rs` (TLS error formatting)
- **Problem:** C12 matched Go for webpki-verified failures and proxied non-TLS replies, and CTRS-150 closed the direct non-TLS reply (a second handshake reads its first bytes). Some macOS platform-verifier failures (a name mismatch, a chain Security.framework rejects other than as `errSecNotTrusted`) still lack Go-compatible details. Only macOS can reproduce them, so they stay unproven and unfixed.
- **Recommendation:** When the owner's macOS laptop is connected, use smolith's verifier to match Docker's remaining platform errors. Keep the existing decision against a direct `h12tiny-tls-system` dependency.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-178 · P4 · Remaining inspect fields and image ID policy

- **Area:** engine · api
- **Where:** `crates/ctrs/src/daemon/api.rs` (`container_inspect`, `host_config`, `image_inspect`); `crates/ctrs/src/daemon/api/shape.rs` (response field ordering)
- **Problem:** Done: `ExecIDs` (the container's execs not yet exited, null for none) and image `Metadata` (always present; `LastTagTime` is the image's arrival time, not Docker's last tag time, and zero for a built image). Still differing, with Docker 29.9.0's values read from a live engine (read-only): `HostConfig.Binds` (the `-v` strings as given, null for none) and `VolumesFrom` (as given) need those lists kept as given, which is an additive defaulted field of `containers.json` (an on-disk change, as CTRS-75's and CTRS-152's were); `ResolvConfPath`, `HostnamePath` and `HostsPath` (`/var/lib/docker/containers/ID/resolv.conf`, `hostname`, `hosts`) and `NetworkSettings.SandboxID` (64 hex) and `SandboxKey` (`/var/run/docker/netns/` and 12 hex) name host files and namespaces that ctrs does not keep on the host; and the image ID policy (Docker's containerd store answers the manifest or index digest, ctrs the config digest).
- **Recommendation:** Owner decisions: (1) the additive `Declared` fields for Binds and VolumesFrom, with the CTRS-198 descriptor; (2) whether the five path and sandbox fields show a path ctrs would own (a per-container directory with real `resolv.conf`, `hostname` and `hosts` files) or stay unset; (3) whether image IDs follow the containerd store's manifest or index digest. Then fill each as moby does and keep the field order in `shape.rs`.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-198 · P4 · D23 small gap: ImageManifestDescriptor after rmi

- **Area:** engine · api
- **Where:** `crates/ctrs/src/daemon/api.rs` (`container_inspect`, `manifest_descriptor`); the container record in `crates/ctrs/src/daemon/engine.rs`
- **Problem:** Container inspect looks up `ImageManifestDescriptor` in the image store, so it disappears once the image is removed. Moby keeps it. (The plain-500 half of this ticket is done: explicit Docker-worded refusals use `Error::Internal`, not `Error::Io`.)
- **Recommendation:** Owner decision: an additive optional container-record field for the manifest descriptor, recorded at create and read as before when absent (old records and old engines stay readable), changes an on-disk format that AGENTS.md calls stable. If agreed, add the field, record it at create, and prefer it over the image-store lookup in `container_inspect`; prove with create, `rmi -f`, inspect on a private engine against Docker.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-207 · P4 · Measure the guest-initiated fallback relay

- **Area:** perf · ports
- **Where:** `crates/ctrs/src/daemon/ports.rs` (`dial_back`); [native performance roadmap](docs/roadmap.md#campaign-native-performance)
- **Problem:** Connection rate and throughput of the new dial-back fallback were not measured against base because the host was busy (D28).
- **Recommendation:** When performance work resumes, run paired, interleaved connection-rate and throughput comparisons on a quiet host. Use `CTRS_TEST_NO_NAT_LEGS` to select the fallback route.
- **Fix with:** make-it-fast
- **Effort:** S

### CTRS-252 · P4 · qualify_release.py macos runs the suites with a plugin that does not run

- **Area:** tests · release qualification
- **Where:** tests/release/qualify_release.py (macos, `--plugins`)
- **Problem:** The macos cell links every `docker-*` file of `--plugins` (default ~/.docker/cli-plugins) into its private DOCKER_CONFIG without running them. On m1-max `docker-compose` was a symlink to a removed OrbStack path, so `docker compose` answered `unknown shorthand flag: 'p' in -p` and six e2e checks (`compose-up`, `-port`, `-dns`, `-ps`, `-down`, `compose-multi-net`) blocked `release-4a262b94` for a host fault (2026-12-18).
- **Recommendation:** Before starting an engine, run `docker compose version` and `docker buildx version` with the cell's DOCKER_CONFIG and refuse, naming the plugin, when either fails.
- **Fix with:** none
- **Effort:** S

### CTRS-253 · P4 · The suites' public.ecr.aws pulls are not retried when the registry answers 429

- **Area:** tests · release qualification
- **Where:** tests/compat-semantics.sh (`setup_pull` of `public.ecr.aws/docker/library/*`, `pull-other-architecture`, the `pull and push` and `image sizes` sections); tests/release/qualify_release.py (`BASE_IMAGES`)
- **Problem:** Anonymous public.ecr.aws answers 429 `Rate exceeded` to a few requests a second from threadripper (8 of 40 manifest requests, 2026-12-18) while Docker Hub's budget is untouched. The archive step retries such a pull, the suites do not: in the Linux amd64 cell of `release-4a262b94` the first run blocked on `pull-other-architecture` and two of three semantics reruns ended on the candidate at an ECR pull (`did not finish`), while the reference, run later, passed.
- **Recommendation:** Retry a rate-limited pull in `setup_pull` and in the checks that pull from public.ecr.aws, as the qualifier's `pull` does, or add `hello-world`, `busybox:1.37`, `httpd:2.4-alpine` and `registry:2` to the `--images` archive; report the ECR budget the way each cell reports Docker Hub's.
- **Fix with:** none
- **Effort:** S