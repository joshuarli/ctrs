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

### CTRS-178 · P4 · Image IDs follow the image's config digest, where Docker's containerd store answers its target digest

- **Area:** engine · api
- **Where:** `crates/ctrs/src/daemon/api.rs` (`image_inspect`, `container_inspect`, `list`, the image list), `crates/ctrs/src/daemon/engine.rs` (`Spec.image_id`)
- **Problem:** The rest of this ticket is done (`ExecIDs`, image `Metadata`, `HostConfig.Binds` and `VolumesFrom` kept as given in the container record, and the host-file and sandbox fields shown empty; see [compatibility](docs/compatibility.md)). What is left is the image ID. Docker 29.9.0 with the containerd image store answers the image's target digest (the index digest, or the manifest's when there is no index); ctrs answers the config digest. Exact before and after, one archive (`alpine:3.22`, saved from Docker 29.9.0) loaded into each, 2026-12-18: ctrs `docker image inspect` `Id`, `docker images` and a container's `Image` read `sha256:812e99317af7009fea987b5ad913e63f8494c2d6e596b59b6ac8b8f91f7766e8` (`812e99317af7`); Docker reads `sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f` (`49340b346798`), which is the `Descriptor.digest` ctrs already reports for that image. Following Docker changes every ID users see in `images`, `ps`, `inspect`, `history`, `--filter ancestor=ID` and scripts that keep an ID, and a container's record keeps only the config digest (`spec.image_id`), so its `Image` after `rmi` needs one more recorded value.
- **Recommendation:** Owner decision: follow Docker's ID (the image root's digest). If yes: show it in the image list and inspect, container inspect `Image` and list `ImageID`; accept both IDs wherever an ID names an image, so scripts holding the config digest keep working; record the target digest in the container record as one more additive defaulted `Declared` field (the CTRS-198 pattern, both directions proved the same way) and fall back to the image store's for older records. If no, record the difference as permanent in `docs/compatibility.md`.
- **Fix with:** reference-parity
- **Effort:** M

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

### CTRS-254 · P4 · Build context transfer runs at about 30 to 50 MB/s

- **Area:** perf · builder
- **Where:** `crates/ctrs/src/daemon/buildgrpc.rs` (`/session` proxy), `crates/ctrs/src/daemon/builder.rs` (`dial`)
- **Problem:** On m1-max, `docker buildx build` reports `transferring context` for a fresh 256 MiB context at 5.3 to 9.2 s. That is the same over `buildctl dial-stdio` and over a guest relay straight to buildkitd's socket (CTRS-140, docs/decisions.md 2026-12-18), while the same VM receives a 112 MB layer in under 0.8 s. So the limit is somewhere other than the route between the host and the builder.
- **Recommendation:** Profile one context upload across the client's `/session` stream, ctrs's proxy and buildkitd's filesync, and look at HTTP/2 flow-control windows and the per-message round trips. Compare with Docker Desktop or OrbStack on the same Mac. Acceptance: the median of 10 gated ABBA pairs of a fresh 256 MiB context drops, by a strict win (ratio ≤ 0.95), against the current route.
- **Fix with:** make-it-fast
- **Effort:** M

### CTRS-255 · P3 · exec, pull and build still wait while the data disk waits for Mac space

- **Area:** engine · data disk (macOS)
- **Where:** `crates/ctrs/src/daemon/engine.rs` (exec, pull, build paths), `crates/ctrs-init/src/linux/agent.rs`; `tests/data-disk.sh`
- **Problem:** CTRS-249 (#117) made `docker run` and `docker start` fail at once with a reason while the Mac is out of space, but `exec`, `pull` and `build` can still wait on a jbd2 commit stuck behind the full host disk (recorded in `docs/install.md`).
- **Recommendation:** Apply the CTRS-249 refusal to exec, pull and build, with `tests/data-disk.sh` cases that require each to exit within 10 s and say why during the stall.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-256 · P4 · A cached guest kernel tree fails to build after a patch's text changes

- **Area:** build · guest kernel
- **Where:** `guest/kernel/build.sh` (reverse-apply of the current patches to the cached tree)
- **Problem:** The build reverse-applies the current patch files to the cached source tree before applying them forward. Once a patch's text has changed, the reverse apply fails, and so does the forward apply; the mac-binds lane had to clear its `ctrs-kbuild` volume by hand (2026-12-18). Fresh builds are unaffected.
- **Recommendation:** Key the cached tree by the hash of the patch series (or keep the applied series beside it and reverse-apply that), so a changed patch rebuilds from the pristine tarball. Regression: change a patch's context and rebuild with a warm cache.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-257 · P3 · The CI evidence gate is new Python automation

- **Area:** CI
- **Where:** `.github/workflows/scripts/check-ci-evidence.py`, `tests/ci/test_check_ci_evidence.py` (#111)
- **Problem:** Fleet policy writes new first-party automation in XSH (Stuff AGENTS.md, "Owned automation: XSH first"); #111 added the evidence gate in Python.
- **Recommendation:** Port the gate and its negative cases to XSH on the pinned runtime (the fleet's `xsh-run` launcher), keeping every check, then delete the Python files.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-258 · P3 · Each `cargo xtask linux` CI build spends about 60 s installing its toolchain inside the container

- **Area:** CI · build
- **Where:** `xtask/src/main.rs` (the linux build container mounts only a registry volume); `.github/workflows/ci.yml` (`arm64-compat-build`)
- **Problem:** After #111, `arm64-compat-build` then its qualification cases (168–269 s, then about 100 s) is the Linux critical path. About 60 s of each build is the in-container nightly install, `apk` and git fetches, repeated every run.
- **Recommendation:** Cache those by exact inputs (toolchain pin, apk set, git revisions): bake them into the build image keyed on its inputs, or mount cached volumes. Measure before and after on warm runs.
- **Fix with:** make-it-fast
- **Effort:** S
