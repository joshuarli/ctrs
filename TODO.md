Prefix: CTRS
Next: 211

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** bench/native/pyramid.py
- **Problem:** Edit passed and W1 Change preflight passes after building host, initramfs, kernel and disk, but perf-gate-ready exits 75 on the busy host, so no timed Change run is qualified.
- **Recommendation:** When perf-gate-ready exits 0, run python3.14 bench/native/pyramid.py run --tier change --name w1-stack, check the gate again immediately after, and close only if the run and gate pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-147 · P2 · Promote ctrs to the owner docker engine and client on Linux

- **Area:** client · install · fleet
- **Where:** ~/usr/bin docker shim; stuff fleet/policy/owned-tools.toml; ~/.agents instructions; docs/install.md
- **Problem:** macOS is done: usr installs release-08ce635 with `sh sync tools ctrs` (tools/sync/ctrs.pin.json), the darwin layer links a `docker` launcher that runs `ctrs client` against the ctrs engine socket with ctrs's owned-tool footer, PATH puts ~/.local/bin ahead of sentry-devenv and OrbStack, and agent instructions state that docker is ctrs. The owner's Mac runs that release (wire protocol 12, API 1.54). Linux is not switched: the only synced Linux host, lisa, runs production containers on Docker Engine, and the server profile installs no ctrs.
- **Recommendation:** Follow usr USR-161 (owner decision on lisa's services, then a server-profile ctrs install, an OpenRC engine service, a per-project migration and moving the launcher to the base layer).
- **Fix with:** orchestrate
- **Effort:** M

### CTRS-210 · P2 · fchmodat on a bind mount fails with EPERM after mount reconciliation hits its entry limit

- **Area:** Bind mounts · virtiofs
- **Where:** macOS engine at fa1b4ed, private engine on m1-max (CTRS_ROSETTA=off); bind mount of a large build tree
- **Problem:** During zig-build's arm64 functional matrix (Zig's `zig build test-functional`, two concurrent containers writing tens of thousands of cache files under a bind-mounted checkout), 99 steps failed with Zig's `failed to enable executable permissions: PermissionDenied`, i.e. `fchmodat(dirfd, path, 0744, 0)` returned EPERM on a just-linked `test.wasm` in the bind mount. The host copy of that file afterwards shows mode 0755. While the failures happened the daemon logged `bind mount change notifications were lost; the guest revalidates` and `bind mount reconciliation reached its entry limit` (limit 20000). Isolated probes in a fresh container (create, write, rename, then chmod; fchmod on O_WRONLY and O_RDONLY fds) all succeed, so the failure needs the overflowed-reconciliation state.
- **Recommendation:** Reproduce by writing more than 20000 files under a bind mount from one container while another chmods freshly renamed files there, and check whether the guest serves stale attributes or ownership after reconciliation overflows. A chmod must not fail with EPERM on a file the container user owns; either keep attributes coherent past the limit or invalidate them on overflow.
- **Fix with:** none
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
- **Problem:** After cargo xtask disk creates a 1 TiB sparse image, kache reads it during an unrelated ctrs-proto compilation, delaying the build; lsof showed the wrapper reading guest/out/data.img.
- **Recommendation:** Exclude generated guest assets from the wrapper input walk; restore the disk before running the engine.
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

### CTRS-182 · P3 · Merge the client cp decoder into the engine decoder

- **Area:** client · archive
- **Where:** docker_client/commands/tar.rs; daemon import decoder
- **Problem:** Since D22 the engine decodes bzip2, xz and zstd for import and cp uploads with host programs; the client keeps its own decoder for cp out, two owners of one fact.
- **Recommendation:** Share one decoder module between client and engine.
- **Fix with:** deduplicate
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

### CTRS-193 · P3 · GwPriority: implement Docker 28 gateway choice

- **Area:** engine · networks
- **Where:** endpoint setup, routing
- **Problem:** Non-zero GwPriority (API 1.48) is refused: Docker 28 chooses the default gateway by priority then network name and moves it on connect and disconnect (D23).
- **Recommendation:** Implement the gateway choice in the guest routing and remove the refusal; check multi-network containers against the reference.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-194 · P3 · save and load --platform are refused

- **Area:** engine · images
- **Where:** save, load
- **Problem:** API 1.48 platform selection for save and load is refused; Docker writes and reads per-platform archives (D23).
- **Recommendation:** Implement per-platform archives.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-195 · P3 · rmi --platform is refused

- **Area:** engine · images
- **Where:** image remove
- **Problem:** API 1.50 image remove platforms is refused; Docker removes per-platform content (D23).
- **Recommendation:** Implement per-platform content removal in the store.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-196 · P3 · Image mounts (--mount type=image) are refused

- **Area:** engine · mounts
- **Where:** create mounts, guest mount kinds
- **Problem:** API 1.48 image mounts are refused; they need a new guest mount kind (D23).
- **Recommendation:** Add an image mount kind backed by the unpacked layers, read-only, as Docker does.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-203 · P3 · Upstream draft: VZ vsock device stalls all connections on one full host socket

- **Area:** upstream · Apple
- **Where:** Virtualization.framework VZVirtioSocketDevice connectToPort
- **Problem:** While a connectToPort connection host socket is full, VZ stops servicing every vsock connection and holds a vCPU (CTRS-187); listener-accepted connections only hold one credit.
- **Recommendation:** Write an Apple Feedback draft with the minimal reproduction from the CTRS-187 decisions entry; the owner decides whether to send it.
- **Fix with:** bug-report
- **Effort:** S

### CTRS-204 · P3 · Agent accept paths dial vsock blocking inside the poll loop

- **Area:** guest · agent
- **Where:** ctrs-init relay.rs accept_engine, accept_ssh_agent
- **Problem:** PID 1 uses a blocking transport::dial (2 s default timeout) inside its single poll loop, so a slow dial stalls every other relay and the control link.
- **Recommendation:** Use dial_within or a non-blocking connect driven by the poll loop.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-205 · P3 · Flaky under host load: remote log unreachable test and data-root lock test

- **Area:** tests · engine
- **Where:** daemon::logfile::remote::tests::unreachable_destinations_fail_as_docker_words_it; daemon::tests::the_second_lock_is_refused
- **Problem:** Each failed once in four full runs on a busy host (freed ephemeral port reused; data-root flock inherited by a concurrently forked child) and passed 20 of 20 alone (D25).
- **Recommendation:** Hold the port while testing refusal; open the lock fd close-on-exec or test it in a child without concurrent forks.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-206 · P3 · Published-port vsock fallback has almost no e2e coverage

- **Area:** tests · ports
- **Where:** tests/e2e.sh published-port cases; daemon NAT leg selection
- **Problem:** A full e2e run sent 3 of 158 published connections over the vsock fallback; covering it needed a source edit that disables NAT legs (D28).
- **Recommendation:** Add a supported test setting that turns NAT legs off and run the published-port, host.docker.internal, Compose and UDP sections both ways.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-68 · P4 · Upstream draft: Docker CLI has no cancellation-socket fallback under a long macOS TMPDIR

- **Area:** upstream · docker cli
- **Where:** docker/cli cli-plugins/socket/socket.go (v29.10.0)
- **Problem:** Past the 104-byte sun_path limit the CLI runs plugins without DOCKER_CLI_PLUGIN_SOCKET, ignores the first SIGINT and orphans buildx when it dies. ctrs client falls back to the per-user temp dir (C2).
- **Recommendation:** Keep as an internal upstream draft in a laputa-systems fork per owned-tools; do not post upstream without consent.
- **Fix with:** bug-report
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

### CTRS-176 · P4 · Random MACs need unsolicited ARP/NA as Docker 28 sends

- **Area:** engine · networks
- **Where:** ctrs-init endpoint setup
- **Problem:** Docker gives each endpoint a random MAC per start and announces it with unsolicited ARP and NA; ctrs derives the MAC from the IP because random MACs broke e2e port-gateway-udp without the announcements (D21).
- **Recommendation:** Send gratuitous ARP and unsolicited NA at endpoint up, then switch to random MACs.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-177 · P4 · Pull network-failure wording

- **Area:** engine · pull
- **Where:** pull error chain
- **Problem:** Pull network-failure wording differs from moby (rest of CTRS-162, D21).
- **Recommendation:** Match moby wording.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-178 · P4 · Remaining inspect fields and image ID policy

- **Area:** engine · api
- **Where:** container and image inspect
- **Problem:** ExecIDs, Binds, VolumesFrom, the three *Path fields, SandboxID/SandboxKey, image Metadata and the image ID policy still differ (rest of CTRS-75, D21).
- **Recommendation:** Fill each field as moby does; decide whether image IDs follow Docker containerd store (manifest or index digest).
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-188 · P4 · Client RSS limit counts the ssh helper the client reaps

- **Area:** tests · client
- **Where:** tests/client/run.py RSS measurement
- **Problem:** OpenSSH buffers about the whole stream (~245 MiB) and wait4 charges it to ctrs because ctrs reaps ssh, while Docker exits without reaping it (C13).
- **Recommendation:** Measure the client process alone, or reap the helper as Docker does.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-189 · P4 · Hook flagValue for repeated and run/create flags; printf Location and width leftovers

- **Area:** client
- **Where:** docker_client hooks, template fmt
- **Problem:** flagValue for repeated flags and run/create flags differs; printf of *time.Location internals and per-value width padding differ (C13).
- **Recommendation:** Match Docker for each.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-192 · P4 · docker-driver builds with --output type=docker|oci|tar|local keep BuildKit 0.31 defaults

- **Area:** engine · builder
- **Where:** daemon gRPC proxy
- **Problem:** The proxy rewrites only solves with a moby export to compatibility 0.15, because it reads only each stream first message and cannot tell other RPCs from a SolveRequest (D24).
- **Recommendation:** Decode the method path to identify Solve and rewrite every export type.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-197 · P4 · Image Identity lacks Signature and Build parts

- **Area:** engine · images
- **Where:** image inspect Identity
- **Problem:** API 1.53 Identity carries only Pull (D23).
- **Recommendation:** Fill Signature from referrers (D24) and Build from build records.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-198 · P4 · D23 small gaps: attach detach keys, h12tiny pilot version, ImageManifestDescriptor after rmi, plain-500 error model

- **Area:** engine · api
- **Where:** attach, h12tiny pilot, container inspect, error types
- **Problem:** Attach accepts detach keys Docker refuses with 400; the h12tiny pilot drops the request API version; ImageManifestDescriptor disappears once the image is removed; moby plain-500 refusals ride on Error::Io (D23).
- **Recommendation:** Match each; give plain refusals their own error variant.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-199 · P4 · client reports broken pipe when an upload is refused early

- **Area:** client · streams
- **Where:** docker_client streamed uploads
- **Problem:** When the engine refuses a streamed upload early (load --platform on ctrs) ctrs client prints broken pipe instead of the engine error (D23).
- **Recommendation:** Read the response on write failure and report it, as the Docker CLI does.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-207 · P4 · Measure the guest-initiated fallback relay

- **Area:** perf · ports
- **Where:** daemon ports.rs dial-back
- **Problem:** Connection rate and throughput of the new dial-back fallback were not measured against base because the host was busy (D28).
- **Recommendation:** Paired, interleaved measurement on a quiet host per docs/performance.
- **Fix with:** make-it-fast
- **Effort:** S

### CTRS-208 · P4 · compat-semantics mirror-blob depends on suite order

- **Area:** tests · mirrors
- **Where:** tests/compat-semantics.sh mirror section; transfer setup pulls httpd:2.4-alpine
- **Problem:** In a full run the transfer section pulls httpd:2.4-alpine first, so the mirrors section sees only manifest GETs and mirror-blob fails (full proof run on 5ba45f5, 972/973).
- **Recommendation:** Use an image no other section pulls, or clear it from the mirror cache before the check.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-209 · P4 · compat-semantics skips xz and zstd import checks when the tools are off PATH

- **Area:** tests · import
- **Where:** tests/compat-semantics.sh import-xz, import-xz-cut, import-zstd
- **Problem:** The checks skip silently when xz or zstd are missing from the suite PATH, so a proof run can pass without them (full proof run on 5ba45f5 skipped 3).
- **Recommendation:** Fail with a named prerequisite instead of skipping, or locate the programs the engine host uses.
- **Fix with:** root-cause
- **Effort:** S

