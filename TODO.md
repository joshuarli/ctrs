Prefix: CTRS
Next: 252

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** `bench/native/pyramid.py` (macOS `w1-stack`); [native performance roadmap](docs/roadmap.md#campaign-native-performance)
- **Problem:** Edit and W1 Change preflight passed, but `perf-gate-ready` returned 75 on the busy host. The recorded W1 `:cohort` run exercises the Scenario tier. A qualified W1 Change run is still unrecorded, and the owner paused performance measurements on 2026-12-05.
- **Recommendation:** When the owner reopens performance work, run `python3.14 bench/native/pyramid.py run --tier change --name w1-stack` with a passing `perf-gate-ready` check before and immediately after the run. Close when the run and both gate checks pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-250 · P2 · A bind mount of a just-recreated Mac path resolves to the deleted directory

- **Area:** guest · virtiofs bind mounts
- **Where:** guest/kernel virtiofs patches; bind-mount path resolution
- **Problem:** Deleting a Mac directory and recreating it at the same path, then starting a container with `-v PATH:/in:ro` within about 1 s, gives a container that sees the old (deleted) directory: `/in/spec.json`, written into the new directory before `docker run`, is ENOENT. Reproduced with a bounded stress loop in xsh's bench (12 workers, path deleted and recreated per run, node reading /in/spec.json): 209/300 failed; 11/15 with one worker; 0/300 with fresh paths; 0/6 after a 2 s or 6 s gap. Renaming the old directory and recreating the path: 5/6 failed and the container silently read and wrote the renamed old directory. Host: macOS arm64, ctrs engine on /Volumes/CodemodeRuns (a separate case-sensitive APFS volume). Found by laputa-systems/xsh bench/codemode, which now avoids the pattern (merge e6dcb20a: fixture spec on stdin, retries in fresh directories). A separate rare EACCES creating a file in a fresh non-root bind mount under load (VM console showed many `bind mount change notifications were lost`) preceded each failure; it may be CTRS-210's case and was not reproduced (0/660).
- **Recommendation:** Make a bind source resolve to the Mac path's current directory at container start (revalidate the source's dentry/inode on mount, or drop cached entries for a path the host reports deleted before attaching it). Acceptance: the delete-and-recreate stress (12 workers, 300 runs, the file written before `docker run`) has 0 failures, and the rename case reads the new directory.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-251 · P2 · GNU tar loses directory identity during Linux kernel extraction on a Mac bind

- **Area:** virtiofs
- **Where:** macOS bind mounts, GNU tar directory metadata restoration
- **Problem:** On arm64 macOS with ctrs docker client 4a262b9 and the local arm64 Linux engine, Niceforge bc195e2 make vm failed extracting the checksum-verified linux-6.18.67.tar.xz in the /work bind. GNU tar on Debian 13.7 reported Directory renamed before its status could be extracted for arch/arm64/tools, arch/powerpc/configs and their parents, then exited 2. No concurrent directory rename was requested. Extraction inside the same container image on its writable layer succeeded and reached kernel compilation.
- **Recommendation:** Compare tar xf linux-6.18.67.tar.xz on a fresh writable Mac bind with a container-local extraction. Check directory identities across the full extraction including delayed chmod and mtime. Add an arm64 macOS regression requiring exit 0 and matching extracted directory metadata without suppressing warnings.
- **Fix with:** worker
- **Effort:** M

### CTRS-15 · P3 · Decide the unused firewall policy and optional backend

- **Area:** Needs owner · firewall feature
- **Where:** crates/ctrs-init/src/linux/firewall.rs; crates/ctrs-init/Cargo.toml
- **Problem:** The Linux force-warn scan reports the typed firewall policy and transaction API unused by production; its crabtables backend is feature gated and used by its own tests. The live networking path uses netlink.rs.
- **Recommendation:** Decide whether to wire the optional backend into production or remove the feature and policy together; preserve the existing build feature until that decision.
- **Fix with:** dead-code-archaeology
- **Effort:** M

### CTRS-16 · P3 · Pin the guest kernel source and bench inputs in sources.lock.json

- **Area:** build inputs
- **Where:** `guest/kernel/build.sh:6` and `:15`, `scripts/ci/kernel-source.sh:11` and `:15`, `bench/native/assets.lock` (`w6_zlib`, `w7_httpie`), `bench/install-ubuntu.sh`
- **Problem:** The guest kernel tarball (`linux-$KVER.tar.xz`, 7.3.7 since CTRS-223) is downloaded with no checksum by both the kernel build and the release source-archive step, and its version lives only in `build.sh`. Bench source inputs keep their own pins in `assets.lock` and shell `fetch_verified` calls. `sources.lock.json` and laputa-buildlib now pin the development tools only.
- **Recommendation:** Add the kernel tarball (version, URL, sha256, size, `license: GPL-2.0-only`) to `sources.lock.json`. Fetch it on the host with `buildlib.locks.fetch_input` and mount it into the kernel build container, and read KVER from the lock in `build.sh` and `kernel-source.sh`. Move the bench source pins the same way. Accept: `cargo xtask kernel` and the release workflow's source archive build from the verified tarball, and a corrupted tarball fails with buildlib's size or hash error. The release workflow changes need the owner's go-ahead.
- **Fix with:** single-source-of-truth
- **Effort:** M

### CTRS-81 · P3 · Native Linux qualification lacks a usable disk and io controller for kernel-effect checks

- **Area:** tests · reference
- **Where:** `tests/compat-semantics.sh:61-74` (`DISK` and `have_io_weight`); `tests/release/qualify_release.py` (`linux`); threadripper
- **Problem:** The Linux release cell already runs its reference dockerd on the host kernel. The 2026-12-05 qualification host, threadripper, lacked the io controller (CTRS-214), so the blkio weight checks skipped. The suites run in privileged containers with an overlay root, so disk detection falls back to `/dev/vda`. The candidate's throttle check failed with `stat /dev/vda: no such file or directory`, and the reference container has the same overlay layout.
- **Recommendation:** Let the linux cell name the host's root disk to the suite (an environment override of `DISK`, which a privileged container can open), and run the cell's resources and update sections on a host whose kernel has the io controller.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-191 · P3 · Stream a large layer into the guest while it downloads

- **Area:** perf · pull
- **Where:** `crates/ctrs/src/daemon/api.rs` (`run_pull`), `crates/ctrs/src/daemon/engine.rs` (`unpack_downloads`), `crates/ctrs-init/src/linux/agent.rs` (`LayerBegin` and `LayerFetch`)
- **Problem:** Pulls already overlap guest unpacking of completed layers with downloads of other layers. A single large layer still has to finish downloading before its guest unpack can start. In D24's historical `postgres:17-alpine` result, pulls took about 700–900 ms and the layer download took about 230 ms.
- **Recommendation:** When performance work resumes, design an install stream that overlaps download and unpack within a layer. Coordinate any wire change with CTRS-140 and CTRS-175, and compare against a paired baseline on the same host.
- **Fix with:** architect
- **Effort:** M

### CTRS-214 · P3 · threadripper's kernel lacks userfaultfd, dnotify and the io controller

- **Area:** tests · Linux host kernel
- **Where:** `tests/kernel-features.sh` (`syscall-userfaultfd`, `syscall-dnotify`, `cgroup-io-weight`); threadripper `7.2.9-2-stable`, Alpine
- **Problem:** A privileged container on threadripper reports `syscall-userfaultfd FAIL: Function not implemented`, `syscall-dnotify FAIL: Invalid argument` and `cgroup-io-weight FAIL:` (no `/sys/fs/cgroup/io.weight`): that kernel is built without `CONFIG_USERFAULTFD`, `CONFIG_DNOTIFY` and the io controller. A Linux host runs containers on its own kernel, so CRIU/userfaultfd workloads, dnotify users (Samba) and `--blkio-weight` cannot be exercised there; `tests/e2e.sh` now skips a kernel-feature check when the host kernel itself lacks the feature, instead of failing it. Production impact: not blocking lisa (no service among caddy, DNS, the tunnel, identity, workerd or the store needs those), but those kernel-effect rows stay unqualified on this host. Rechecked 2026-12-15: threadripper still runs `7.2.9-2-stable` with no `/dev/userfaultfd` and no `vm.unprivileged_userfaultfd` sysctl, so the userfaultfd and dnotify findings stand. The root `/sys/fs/cgroup/cgroup.controllers` does list `io`, so the `cgroup-io-weight` failure comes from the controller not being delegated to the container's cgroup, not from the kernel; check `cgroup.subtree_control` along the container's path before treating it as a kernel gap.
- **Recommendation:** Run the kernel-feature check on a host whose kernel enables them (or enable them on threadripper) and record the result in the Linux evidence; keep the skip for hosts that do not.
- **Fix with:** none
- **Effort:** S

### CTRS-248 · P3 · buildx --load from a docker-container builder fails after a long layer export

- **Area:** engine · build
- **Where:** image load path used by docker buildx --load (docker-container driver) on threadripper, ctrs release-772088ff
- **Problem:** On threadripper (load 100-190), `docker buildx build --builder <docker-container builder, cpu-quota 8 CPUs> --load` failed three times at the final step with `ERROR: no active session for <id>: context deadline exceeded` after `exporting layers` took 92 s, 340 s and 925 s (laputa-systems/stuff docker/musl build-graviola-native stage, about 3 GB; laputa-systems/asterinas osdk-final, about 4 GB), every build step having succeeded. The same osdk-final build with --load through the default ctrs builder on m1-max loaded normally. Whether the session expires in the buildx client or the load stream into ctrs stalls is not yet established.
- **Recommendation:** Reproduce with a multi-GB image through a docker-container builder on a Linux host, compare with Docker Engine on the same host, and fix the load path (or document the limit) so --load succeeds; acceptance: an e2e case loads a 4 GB image from a docker-container builder. An unqualified hypothesis is parked on branch `fix/ctrs-248-load-session`; see the [D2 checkpoint](docs/roadmap.md#d2-long-linux-buildx-load-checkpoint).
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-249 · P3 · Operations that need the guest agent wait while the data disk waits for Mac space

- **Area:** guest · agent
- **Where:** `crates/ctrs-init/src/linux/agent.rs` (`serve`), `crates/ctrs-init/src/linux/trim.rs` (`spawn`), `tests/data-disk.sh` (case 4)
- **Problem:** While data-disk writes wait for Mac space (CTRS-237), the single request loop stops answering. The blocking operation has not been identified. Scheduled trim calls `syncfs` and `FITRIM` in a forked child. `docker run`, `exec`, `pull` and `build` can wait without an error until space returns. `docker info` and `ctrs engine status` already answer and report the wait.
- **Recommendation:** Identify the operation blocking the request loop and move it out of that loop, or return the Mac-full error to requests that need to write while the guard detects the condition. In `tests/data-disk.sh` case 4, `docker run` must succeed or return an error within 10 s while writes wait.
- **Fix with:** root-cause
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

### CTRS-175 · P4 · Log timestamps need guest-side nanosecond stamps

- **Area:** engine · logs
- **Where:** `crates/ctrs/src/daemon/engine.rs` (`logfile::take` call), `crates/ctrs/src/daemon/logfile.rs` (capture timestamps)
- **Problem:** macOS wall clock resolves 1 µs, so ctrs log timestamps have microsecond resolution where Docker has nanoseconds (CTRS-61, D21).
- **Recommendation:** Stamp container output in the guest and carry the stamp on the wire (additive).
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-178 · P4 · Remaining inspect fields and image ID policy

- **Area:** engine · api
- **Where:** `crates/ctrs/src/daemon/api.rs` (`container_inspect`, `host_config`, `image_inspect`); `crates/ctrs/src/daemon/api/shape.rs` (response field ordering)
- **Problem:** Done: `ExecIDs` (the container's execs not yet exited, null for none) and image `Metadata` (always present; `LastTagTime` is the image's arrival time, not Docker's last tag time, and zero for a built image). Still differing, with Docker 29.9.0's values read from a live engine (read-only): `HostConfig.Binds` (the `-v` strings as given, null for none) and `VolumesFrom` (as given) need those lists kept as given, which is an additive defaulted field of `containers.json` (an on-disk change, as CTRS-75's and CTRS-152's were); `ResolvConfPath`, `HostnamePath` and `HostsPath` (`/var/lib/docker/containers/ID/resolv.conf`, `hostname`, `hosts`) and `NetworkSettings.SandboxID` (64 hex) and `SandboxKey` (`/var/run/docker/netns/` and 12 hex) name host files and namespaces that ctrs does not keep on the host; and the image ID policy (Docker's containerd store answers the manifest or index digest, ctrs the config digest).
- **Recommendation:** Owner decisions: (1) the additive `Declared` fields for Binds and VolumesFrom, with the CTRS-198 descriptor; (2) whether the five path and sandbox fields show a path ctrs would own (a per-container directory with real `resolv.conf`, `hostname` and `hosts` files) or stay unset; (3) whether image IDs follow the containerd store's manifest or index digest. Then fill each as moby does and keep the field order in `shape.rs`.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-197 · P4 · Image Identity lacks the Signature part

- **Area:** engine · images
- **Where:** image inspect Identity
- **Problem:** API 1.53 Identity carries Pull and (since 2026-11-30) Build, but not Signature: moby fills it only by verifying sigstore bundles and simple signing (daemon/containerd image_identity.go imageIdentity policyVerifier), which needs a signature-verification dependency ctrs does not have (D23).
- **Recommendation:** Decide whether to take a sigstore verification dependency (vet maintenance, weight, license); if yes, fill Signature from referrers (D24) as moby does; if no, record the refusal as permanent in docs/compatibility.md.
- **Fix with:** reference-parity
- **Effort:** S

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

### CTRS-226 · P4 · watch-recovery.sh: inode-identity checks flake and the log check misses messages across an idle sleep

- **Area:** tests · bind mounts
- **Where:** tests/watch-recovery.sh
- **Problem:** The guest-created inode identity checks failed 2 of 2 runs on 6.18.58 and 1 of 5 on 7.3.7; and the degradation-log check reads vm-console.log by byte offset, which the next boot rewrites when the VM idles out during the 200,000-name rename, so it passes only with CTRS_IDLE_SECS=0 (CTRS-223 lane, 2026-11-30). 2026-12-04 (CTRS-230): patch 0018 left every entry a root lookup named stale, including the agent's lookups of host echoes of guest writes, and virtiofs deleted such entries at their last dput, evicting the inode; Apple's server gives a forgotten file a new inode number, so this check's stat and ls -i could disagree. Patch 0020 keeps those inodes; the identity check passed in 3 of 3 watch-recovery.sh runs on it. That is consistent with this flake but does not prove it is the cause.
- **Recommendation:** Root-cause the identity flake; read the log from the daemon's console capture across boots (or hold the VM awake for the test) instead of a byte offset.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-227 · P4 · Recheck the conformance localnet fixture on the current guest kernel

- **Area:** tests · conformance
- **Where:** conformance/fixtures/netns-localnet.sh:7, conformance/fixtures/README.md:26
- **Problem:** The localnet fixture and its README both describe behavior observed on Linux 6.18.58. The default guest kernel is 7.3.7, and neither location cites a rerun on that version.
- **Recommendation:** Run the fixture on the default guest kernel and update the behavior and version in both locations.
- **Fix with:** none
- **Effort:** S

### CTRS-236 · P4 · Release qualification omits the remaining Docker Hub pull budget

- **Area:** tests · release qualification
- **Where:** tests/release/qualify_release.py (fresh candidate and reference engines per cell); tests/e2e.sh, tests/compat-semantics.sh, tests/arm64-build.sh (Docker Hub and public.ecr.aws pulls)
- **Problem:** `--images` preloads the suites' base images into both engines from one archive. The qualifier's archive-building step retries rate-limited pulls every 60 s for up to five attempts. In the `release-29c194f1` run, each cell using the archive finished with anonymous pulls remaining. The suites' pull checks still reach Docker Hub, and the per-cell report omits the remaining budget needed to diagnose rate-limit failures.
- **Recommendation:** Report Docker Hub's remaining budget in each cell's report (a `HEAD` of `registry-1.docker.io/v2/ratelimitpreview/test/manifests/latest` with an anonymous token spends no pull). If a cell still needs more than the budget leaves, owner decision: a read-only Docker Hub token mounted as the cell's DOCKER_CONFIG for both engines, or a docker.io pull-through mirror configured identically in both; the fleet's oci.17166969.xyz serves only published repositories, not a pull-through.
- **Fix with:** none
- **Effort:** S

### CTRS-239 · P4 · SO_RCVTIMEO and SO_SNDTIMEO read back rounded up to the guest's 4 ms tick (HZ=250)

- **Area:** guest · kernel
- **Where:** guest/kernel/ctrs.config (CONFIG_HZ, unset so 250); xtask/src/main.rs guest_kernel_leaves_out_unpromoted_options (CONFIG_HZ_1000)
- **Problem:** Linux stores socket timeouts in jiffies and rounds up, so on the guest a 50,000 us SO_RCVTIMEO reads back as 52,000 us (python:3.13-alpine on a 7.3.7 guest, 2026-12-05). Kernels built with HZ=100 or HZ=1000 read it back exactly. bctl's native syscall_edges reference checks the exact value (`sk-unix-rcvtimeo-eagain`), so it fails on the macOS engine once CTRS-232's AF_UNIX OOB check passes. The same fixture also fails 22 checks by design: AF_VSOCK sockets and the always-on seccomp boundary filter (`sc-get-seccomp-0`, `vs-*`), which are ctrs's security boundary and stay.
- **Recommendation:** Owner decision: keep HZ=250 (Debian's arm64 default; CONFIG_HZ_1000 was rejected for the guest and needs a new recorded decision) and have bctl's fixture accept a tick-rounded timeout, or select HZ=100 or HZ=1000 with a measured cost. Either way bctl's syscall_edges native row also needs its vsock and seccomp-mode rows taken out of the macOS run.
- **Fix with:** none
- **Effort:** S

### CTRS-242 · P4 · The image identity checks depend on Docker's builder having fetched the base image from Docker Hub

- **Area:** tests · release qualification
- **Where:** `tests/compat-semantics.sh:3205` (`api-images-manifest-identity-1.54`) and `:3228` (`api-image-identity-1.53`); `tests/release/qualify_release.py` (`--images`)
- **Problem:** With `--images` the suites' alpine:3.23 is loaded, not pulled, so neither engine records a docker.io pull source for it. Docker's BuildKit then resolves `FROM alpine:3.23` from Docker Hub during the suite's build sections and labels the engine's content, which gives the image `Identity.Pull` docker.io/library/alpine; ctrs's builder keeps its own content store and leaves the engine's image untouched. Shown on 2026-12-05 against Docker 29.5.2 and `release-29c194f1`: after load both report `Identity: null`, after a classic build both still null, after `docker buildx build` Docker reports docker.io/library/alpine and ctrs null. Both checks therefore fail on the candidate only and `qualify_release.py` reports them as blockers in the macOS and amd64 cells, although a pulled image passes them on both engines.
- **Recommendation:** Owner decision: either make the API section pull `$I` from `$PULL_HOST` before the identity checks, so they test a pull's identity and not a build's side effect (one Docker Hub pull per engine), or record a builder-resolved base image's source on the engine's content as Docker does. Acceptance: with `--images` both checks agree on the candidate and the reference.
- **Fix with:** none
- **Effort:** S

### CTRS-247 · P4 · Root cannot read a mode-0200 bind file, write a mode-0400 one or create in a mode-0500 bind directory on macOS

- **Area:** guest · kernel · virtiofs
- **Where:** guest/kernel/patches/0023-fuse-virtiofs-open-unreadable-dirs.patch (the directory open it fixes); fs/fuse/file.c fuse_open, fs/fuse/dir.c create, mkdir, unlink and rename paths
- **Problem:** Apple's virtiofs server performs every open and directory change with the access of the Mac user that owns the share, so it refuses what the entry's owner bits deny even when the guest allowed the caller. On `release-772088ff` (2026-12-05, m1-max private engine) root in a container got EACCES reading a file it created with `umask 577`, appending to a mode-0400 file and touching a file in a mode-0500 directory; Linux and Docker allow all three through `CAP_DAC_OVERRIDE`. Patch 0023 covers only listing a directory without owner read (CTRS-238).
- **Recommendation:** Extend 0023's override to `FUSE_OPEN` of a regular file (owner read for a read open, owner write for a write open) and to the directory-changing requests (owner write and search on the parent), keeping its rule that only an access the guest already allowed is retried and only owner bits are added; `fuse_open` can already hold the inode lock for a truncating open, so the file path cannot take it again. Add a `tests/e2e.sh` case for each.
- **Fix with:** root-cause
- **Effort:** M

