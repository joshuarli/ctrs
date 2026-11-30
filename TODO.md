Prefix: CTRS
Next: 222

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** bench/native/pyramid.py
- **Problem:** Edit passed and W1 Change preflight passes after building host, initramfs, kernel and disk, but perf-gate-ready exits 75 on the busy host, so no timed Change run is qualified.
- **Recommendation:** When perf-gate-ready exits 0, run python3.14 bench/native/pyramid.py run --tier change --name w1-stack, check the gate again immediately after, and close only if the run and gate pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-13 · P3 · ARM64 qualification platform case fails under emulation

- **Area:** Needs environment · ARM64 qualification
- **Where:** .github/workflows/ci.yml ARM64 qualification job; tests/arm64-build.sh --case platform
- **Problem:** After fixing the job's --case arguments (PR #7), the AMD64-to-ARM64 qualification runner executes its cases on the hosted runner. The platform case fails ("MISS platform case failed", logs under .work/tmp/qemu-accel/isolated-ctrs-platform-*) right after the multi-platform OCI load check. The job was already red on main (argument parsing), so this case had never run in CI. The other qualification cases (arch refusal, build scripts not emulated, failed pull surfaced) pass. Run 44770575746.
- **Recommendation:** Download the preserved failure logs from a rerun with an artifact upload, or reproduce with tests/arm64-build.sh --case platform on an x86-64 Linux host with QEMU binfmt, then fix the case or the runner.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-14 · P3 · Kache hashes the sparse guest disk during Rust builds

- **Area:** Needs environment · build wrapper
- **Where:** guest/out/data.img; kache rustc wrapper
- **Problem:** After cargo xtask disk creates a 1 TiB sparse image, kache reads it during an unrelated ctrs-proto compilation, delaying the build; lsof showed the wrapper reading guest/out/data.img. Reproduced 2026-11-30: a cold `cargo build -p ctrs-proto` took 623 s with kache-engine holding guest/out/data.img open. Root cause is kache's workspace tree guard hashing every file by content; fixed in joshuarli/kache#198 (key files of 64 MiB or more by identity: 1.5 s, nothing under guest/out opened). Until it is merged and installed, keep data.img out of the tree for engine work (CTRS_GUEST_DIR pointing at a directory under .work) or build with KACHE_DISABLED=1.
- **Recommendation:** Merge joshuarli/kache#198, install the kache that carries it, and confirm a cold cargo build -p ctrs-proto with guest/out/data.img present opens nothing under guest/out; then close. KACH-91 tracks the same cap for declared build-script input directories.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-15 · P3 · Decide the unused firewall policy and optional backend

- **Area:** Needs owner · firewall feature
- **Where:** crates/ctrs-init/src/linux/firewall.rs; crates/ctrs-init/Cargo.toml
- **Problem:** The Linux force-warn scan reports the typed firewall policy and transaction API unused by production; its crabtables backend is feature gated and used by its own tests. The live networking path uses netlink.rs.
- **Recommendation:** Decide whether to wire the optional backend into production or remove the feature and policy together; preserve the existing build feature until that decision.
- **Fix with:** dead-code-archaeology
- **Effort:** M

### CTRS-16 · P3 · Pin the guest kernel source and bench inputs in sources.lock.json

- **Area:** build inputs
- **Where:** guest/kernel/build.sh:19, scripts/ci/kernel-source.sh:15, bench/native/assets.lock (`w6_zlib`, `w7_httpie`), bench/install-ubuntu.sh
- **Problem:** The guest kernel tarball (`linux-6.18.58.tar.xz`) is downloaded with no checksum by both the kernel build and the release source-archive step, and its version lives only in `build.sh`. Bench source inputs keep their own pins in `assets.lock` and shell `fetch_verified` calls. `sources.lock.json` and laputa-buildlib now pin the development tools only.
- **Recommendation:** Add the kernel tarball (version, URL, sha256, size, `license: GPL-2.0-only`) to `sources.lock.json`. Fetch it on the host with `buildlib.locks.fetch_input` and mount it into the kernel build container, and read KVER from the lock in `build.sh` and `kernel-source.sh`. Move the bench source pins the same way. Accept: `cargo xtask kernel` and the release workflow's source archive build from the verified tarball, and a corrupted tarball fails with buildlib's size or hash error. The release workflow changes need the owner's go-ahead.
- **Fix with:** single-source-of-truth
- **Effort:** M

### CTRS-20 · P3 · SCHED_FIFO thread that switched itself in place is never preempted in the guest

- **Area:** guest kernel · scheduler
- **Where:** Linux 6.18.58 scheduler as built by guest/kernel/build.sh (KVER); reproducer tests/sched-fifo-progress.sh; evidence docs/evidence/guest-kernel-features-2026-11-28.md#ctrs-20-sched_fifo-progress
- **Problem:** Reproduced on the ctrs guest (6.18.58, 17 vCPUs), 4 of 6 trials, matching crabc's getset stall (3 of 6 on OrbStack). A running SCHED_OTHER thread makes itself SCHED_FIFO 10 with pthread_setschedparam and spins without blocking; a SCHED_FIFO 20 thread pinned to the same CPU then wakes from its own nanosleep timer and is never scheduled (state R, nr_switches 1, 0 ms runtime) while the owner runs at full speed (500 ms sum_exec_runtime per 0.5 s), until RLIMIT_RTTIME or SIGKILL. A SCHED_OTHER task pinned to that CPU is not served by the fair deadline server either. The CPU recovers once the switched thread blocks: one 1 ms sleep after the policy change stalls 0 of 6 (pair-sleep), as does turning FIFO before the waiter exists and then blocking (0 of 8). Ruled out: RT throttling (sched_rt_runtime_exceeded is compiled only with CONFIG_RT_GROUP_SCHED, which ctrs leaves off; one FIFO spinner per vCPU leaves an ordinary thread progressing with gaps of 949-1,247 ms, 16 of 16 trials), timer migration (kernel.timer_migration=0 still stalls), IPI delivery and vCPU preemption (12,000 membarrier IPIs to spinning vCPUs, none lost). Not caused by a ctrs option or config.
- **Recommendation:** Identify the upstream scheduler change: run tests/sched-fifo-progress.sh against a later 6.18.y stable and a current mainline kernel (KVER override in a private build), bisect if one passes, and carry the fix as a guest/kernel patch or a KVER bump, with a decision record. Until then crabc's fixture can block once after its in-place pthread_setschedparam (the pair-sleep shape) to separate this guest defect from libc behavior.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-81 · P3 · No native Linux Docker reference for kernel-effect cells

- **Area:** tests · reference
- **Where:** docs/roadmap.md replacement compatibility reference; josh@threadripper
- **Problem:** The devbox reference shares the ctrs guest kernel, so kernel effects (blkio, iocost vs BFQ) are unqualified on ordinary Docker hosts. threadripper answers SSH but its dockerd is stopped and starting it needs root.
- **Recommendation:** Owner: start dockerd on threadripper (or grant a rootless Docker there), then rerun the resources and update sections against it.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-157 · P3 · Default-driver rebuilds leak one blob each (rebuild-store-bounded)

- **Area:** engine · images
- **Where:** e2e rebuild-store-bounded; blob GC
- **Problem:** 211 blobs after two rebuilds, 214 after five, at ea196b6 and after D18: each default-driver rebuild leaves one unreferenced blob the collector keeps. D19 could not reproduce it at base in six setups including D18's suite order; `rebuild-store-bounded` now names each blob that stays, with size, first bytes and whether a record names it. D20 tried seven more setups (fresh engine, a second full e2e pass, D18's run without Compose, the rebuild loop by hand on three long-lived engines, one hosting the devbox): each rebuild added and freed six blobs.
- **Recommendation:** Root-cause which blob loses its lease or record and collect it; keep the e2e bound.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-187 · P3 · Engine wedges under large cp over a mounted engine socket; stdin EOF never reaches run -i

- **Area:** engine · streams
- **Where:** daemon attach/archive over the engine socket bind-mounted into a container
- **Problem:** Over ssh to a devbox whose docker talks to the ctrs engine socket mounted into it, stdin EOF never reaches a run -i container (reproduced with the stock Docker CLI; the same against the reference engine works). During 512 MiB cp cases on that path the engine stopped answering exec and kill and took over 180 s to stop (C13). The engine-wide stall half is fixed (D25, 2026-11-29: Virtualization.framework stops every vsock connection while a host-initiated connection's host socket is full; guest copy streams are now windowed). Open: stdin EOF over ssh into a devbox using the mounted socket, which did not reproduce without ssh.
- **Recommendation:** Reproduce without ssh first (docker run -i through the mounted socket with a closing stdin, then a 512 MiB cp), find where half-close and back-pressure stall in the daemon socket relay, and add both as e2e checks.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-191 · P3 · Stream a large layer into the guest while it downloads

- **Area:** perf · pull
- **Where:** pull path, guest install, wire protocol
- **Problem:** After D24 the postgres:17-alpine pull is about 700–900 ms; the decode starts only after the ~230 ms download. Streaming would start it about 200 ms earlier but needs a guest install fed from a host-opened connection and per-layer coordination (rest of CTRS-183).
- **Recommendation:** Design with the next wire-protocol bump, together with CTRS-140 (vsock relay for buildkitd) and CTRS-175 (guest log stamps); measure paired against D24.
- **Fix with:** architect
- **Effort:** M

### CTRS-214 · P3 · threadripper's kernel lacks userfaultfd, dnotify and the io controller

- **Area:** tests · Linux host kernel
- **Where:** `tests/kernel-features.sh` (`syscall-userfaultfd`, `syscall-dnotify`, `cgroup-io-weight`); threadripper `7.2.9-2-stable`, Alpine
- **Problem:** A privileged container on threadripper reports `syscall-userfaultfd FAIL: Function not implemented`, `syscall-dnotify FAIL: Invalid argument` and `cgroup-io-weight FAIL:` (no `/sys/fs/cgroup/io.weight`): that kernel is built without `CONFIG_USERFAULTFD`, `CONFIG_DNOTIFY` and the io controller. A Linux host runs containers on its own kernel, so CRIU/userfaultfd workloads, dnotify users (Samba) and `--blkio-weight` cannot be exercised there; `tests/e2e.sh` now skips a kernel-feature check when the host kernel itself lacks the feature, instead of failing it. Production impact: not blocking lisa (no service among caddy, DNS, the tunnel, identity, workerd or the store needs those), but those kernel-effect rows stay unqualified on this host.
- **Recommendation:** Run the kernel-feature check on a host whose kernel enables them (or enable them on threadripper) and record the result in the Linux evidence; keep the skip for hosts that do not.
- **Fix with:** none
- **Effort:** S

### CTRS-217 · P3 · Agent take-over treats an empty or unparsable agent.lock as a live engine and trusts a recorded pid

- **Area:** engine · service · Linux host
- **Where:** crates/ctrs-init/src/linux/mod.rs take_over_from
- **Problem:** take_over reads the holder's pid from agent.lock; an empty or unparsable file is treated as a live engine, and the recorded pid is signalled (SIGTERM, SIGKILL) without checking it is still the process holding the lock, so a reused pid could be an unrelated process. Found while fixing CTRS-211.
- **Recommendation:** Identify the holder from the lock itself (/proc/locks or F_OFD_GETLK) rather than the file's text before signalling, and treat an unreadable file as unknown, not live.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-218 · P3 · docker load re-points a name to a rootless record when manifest.json names another platform than index.json

- **Area:** engine · images
- **Where:** crates/ctrs-image/src/archive.rs load_inner (the roots.iter().find(config_digest) fallback in the manifest.json loop)
- **Problem:** Loading an archive carrying both index.json and a manifest.json whose entry names a different platform than the archive's host-platform record (for example a multi-platform docker save taken on another architecture) re-points the name to a rootless record built from that config, losing the index root: image inspect reports that platform with Descriptor = its manifest and no Manifests. Found by the CTRS-194 lane.
- **Recommendation:** Prefer the index root for a name both files give; add a load test with a two-platform archive saved on the other architecture.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-219 · P3 · Adding a new endpoint's default route fails intermittently with ENETUNREACH under load

- **Area:** engine · networks
- **Where:** crates/ctrs-init/src/linux/net.rs gateway selection (the 2 s retry around the default route)
- **Problem:** With GwPriority gateway selection (CTRS-193) the agent sometimes gets ENETUNREACH adding a fresh endpoint's default route on a heavily loaded host; the lane added a retry of up to 2 s and did not isolate the cause (likely the route added before the interface's address or link is up).
- **Recommendation:** Find the ordering that makes the gateway unreachable (address and link state at route time), fix the order, and remove the retry.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-140 · P4 · Build context upload ~16% slower through buildctl dial-stdio

- **Area:** perf · builder
- **Where:** daemon builder::dial
- **Problem:** CTRS-132 moved buildkitd off TCP; the engine now reaches it by exec of buildctl dial-stdio, and a fresh 256 MiB context upload takes a median 3.27 s against 2.81 s (3 runs, loaded host, indicative).
- **Recommendation:** A guest relay from vsock to the container unix socket would restore the speed; it needs a wire change, so do it with the next protocol bump.
- **Fix with:** make-it-fast
- **Effort:** M

### CTRS-150 · P4 · Client TLS failures use rustls wording, not Go

- **Area:** client · registry
- **Where:** ctrs-image http_client errors
- **Problem:** Name mismatch, expired certificate and other TLS failures print rustls text where Docker prints Go crypto/tls and x509 wording (C10). C11: a non-TLS answer that does not start with HTTP/ is reported as server gave HTTP response to HTTPS client where Go says first record does not look like a TLS handshake. C12 matched Go for webpki-verified failures (all of Linux; macOS with certs.d or SSL_CERT_FILE) and proxied non-TLS answers. Remaining: macOS platform-verifier wording and the direct-connection non-TLS answer, both waiting on smolith's verifier hook and first-record access (laputa-systems/smolith TODO, filed 2026-11-29); the lead decided against a direct h12tiny-tls-system dependency.
- **Recommendation:** Map rustls errors to Go x509 messages for the common failures.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-175 · P4 · Log timestamps need guest-side nanosecond stamps

- **Area:** engine · logs
- **Where:** log capture
- **Problem:** macOS wall clock resolves 1 µs, so ctrs log timestamps have microsecond resolution where Docker has nanoseconds (CTRS-61, D21).
- **Recommendation:** Stamp container output in the guest and carry the stamp on the wire (additive).
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-178 · P4 · Remaining inspect fields and image ID policy

- **Area:** engine · api
- **Where:** container and image inspect
- **Problem:** ExecIDs, Binds, VolumesFrom, the three *Path fields, SandboxID/SandboxKey, image Metadata and the image ID policy still differ (rest of CTRS-75, D21).
- **Recommendation:** Fill each field as moby does; decide whether image IDs follow Docker containerd store (manifest or index digest).
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-197 · P4 · Image Identity lacks the Signature part

- **Area:** engine · images
- **Where:** image inspect Identity
- **Problem:** API 1.53 Identity carries Pull and (since 2026-11-30) Build, but not Signature: moby fills it only by verifying sigstore bundles and simple signing (daemon/containerd image_identity.go imageIdentity policyVerifier), which needs a signature-verification dependency ctrs does not have (D23).
- **Recommendation:** Decide whether to take a sigstore verification dependency (vet maintenance, weight, license); if yes, fill Signature from referrers (D24) as moby does; if no, record the refusal as permanent in docs/compatibility.md.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-198 · P4 · D23 small gaps: ImageManifestDescriptor after rmi, plain-500 error model

- **Area:** engine · api
- **Where:** attach, h12tiny pilot, container inspect, error types
- **Problem:** ImageManifestDescriptor disappears from container inspect once the image is removed (moby keeps it); moby plain-500 refusals ride on Error::Io (D23). Attach detach keys and the h12tiny pilot version were fixed on 2026-11-30.
- **Recommendation:** Record the manifest descriptor in the container record at create (an additive optional field; record format is a stable contract, so decide the field first) and give plain refusals their own error variant (needs a match arm in crates/ctrs/src/daemon/builder.rs:1480 as well as api.rs).
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-207 · P4 · Measure the guest-initiated fallback relay

- **Area:** perf · ports
- **Where:** daemon ports.rs dial-back
- **Problem:** Connection rate and throughput of the new dial-back fallback were not measured against base because the host was busy (D28).
- **Recommendation:** Paired, interleaved measurement on a quiet host per docs/performance.
- **Fix with:** make-it-fast
- **Effort:** S

### CTRS-216 · P4 · Image-mount overlays stay mounted until the agent restarts

- **Area:** engine · mounts
- **Where:** crates/ctrs-init/src/linux/volmount.rs image mounts (/run/ctrs/image-mounts/<config digest>)
- **Problem:** Each image used by a --mount type=image gets a read-only overlay in the agent's /run/ctrs/image-mounts, mounted once and never unmounted while the agent runs; moby unmounts an image mount with its container. Distinct image mounts accumulate mounts (tmpfs, so nothing survives a restart).
- **Recommendation:** Reference-count the overlay per container and unmount it when the last container using it is removed; add a check that the mount is gone after the container is.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-220 · P4 · Client: --umask range, hooks after a failed client init, zstd skippable frames

- **Area:** client
- **Where:** crates/ctrs/src/docker_client/commands/copts.rs (--umask), network commands' hook path, crates/ctrs/src/archive_decode.rs zstd detection
- **Problem:** Found by the CTRS-189 lane against Docker CLI 29.10.0: ctrs client accepts only --umask 0000-0777 where Docker accepts any octal; network commands run plugin hooks after a client-initialization failure, where Docker does not; zstd skippable-frame detection deviates from go-archive's DetectCompression.
- **Recommendation:** Match Docker for each, with offline cases against the pinned CLI.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-221 · P4 · cargo clippy --features h12tiny fails on three lints

- **Area:** build · lint
- **Where:** crates/ctrs/src/daemon/h12tiny.rs:197, :210; crates/ctrs/src/daemon/mod.rs:317
- **Problem:** make lint covers default features only; with the off-by-default h12tiny pilot feature, clippy -D warnings reports three lints (pre-existing, seen by the CTRS-198 lane).
- **Recommendation:** Fix the three lints and lint the feature build too.
- **Fix with:** none
- **Effort:** S

