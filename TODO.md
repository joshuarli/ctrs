Prefix: CTRS
Next: 237

### CTRS-231 · P1 · Recover the data disk after a guest journal abort

- **Area:** storage
- **Where:** crates/ctrs-init/src/linux/mod.rs, crates/ctrs/src/guest.rs
- **Problem:** After lost vda writes, ext4 aborted its journal and entered emergency read-only mode. New containers exited 125 with EROFS even after host space was available. Existing and paused workloads still occupied the VM.
- **Recommendation:** Surface the degraded disk state and document a workload-preserving maintenance path. Identify the active backing file, quiesce the VM, retain an offline copy, replay and repair a copy, then verify filesystem integrity, retained volumes and a fresh container start. On an APFS clone of the affected active disk, journal replay alone left free-block and free-inode count errors. Automatic e2fsck repair followed by a forced read-only check produced a clean filesystem. A separate engine booted a clone of the repaired disk with its own data root, socket and state. A fresh container read the pre-existing qualification volume, wrote to its root filesystem and exited 0. The shared daemon later reported an unexpected VM stop at 18:39 UTC on December 2. The next request booted the VM. Ext4 mounted read-write with a filesystem error warning and recommended e2fsck. A fresh container then read the qualification volume and wrote its root filesystem. The previously running and paused builders showed exit 255. Offline repair of this active disk still requires a maintenance window.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-233 · P1 · Prevent host disk exhaustion from aborting the guest journal, and fsck a data disk with recorded errors at boot

- **Area:** guest · storage
- **Where:** crates/ctrs-init/src/linux/mod.rs (data disk mount); crates/ctrs-vmm/src/apple.rs (disk attachment)
- **Problem:** On 2026-12-03 at 11:36 the owner's Mac ran out of space while data.img was being written. The guest logged an ext4 IO failure and remounted /dev/vda `emergency_ro`. From then on every container write and every `docker build` failed (`write /var/lib/buildkit/runc-overlayfs/containerdmeta.db: read-only file system`, container logs `No space left on device`), for every client, even after host space returned to 22 GiB. Only `ctrs engine restart` recovered it, and that boot mounted the filesystem with `Filesystem error recorded from previous mount: IO failure ... mounting fs with errors, running e2fsck is recommended` and did not run e2fsck. docs/install.md already lists full-disk recovery as unqualified; this is the concrete failure. Related: CTRS-229 (fixed) made data.img grow without bound; the guest now trims freed blocks, which slows host exhaustion but does not prevent it.
- **Recommendation:** CTRS-231 owns recovery from emergency read-only; this ticket covers prevention and the boot check it leaves open. (1) Before host free space runs out, fail writes to the virtual disk with ENOSPC (or pause the VM) so the guest never sees an IO failure. (2) On boot, run `e2fsck -p` on /dev/vda (`-y` when the superblock records errors) before mounting it; today a restart mounts a filesystem with recorded errors unchecked. Acceptance: an e2e that fills the host volume during container writes and then frees space leaves the guest filesystem read-write and error-free, and a boot over a disk with recorded errors runs fsck before mount.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** bench/native/pyramid.py
- **Problem:** Edit passed and W1 Change preflight passes after building host, initramfs, kernel and disk, but perf-gate-ready exits 75 on the busy host, so no timed Change run is qualified.
- **Recommendation:** When perf-gate-ready exits 0, run python3.14 bench/native/pyramid.py run --tier change --name w1-stack, check the gate again immediately after, and close only if the run and gate pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-222 · P2 · Container starts intermittently fail with "switch user" and an errno setuid never returns

- **Area:** engine · containers
- **Where:** crates/ctrs-init/src/linux/container.rs:1948 (setgroups/setgid/setuid in the container child); crates/ctrs-init/src/linux/agent.rs (threads the agent starts)
- **Problem:** On the owner's macOS engine (build db14ef9) nine container starts on 2026-11-30 failed with `runc create failed: unable to start container process: error during container init: switch user: No such file or directory (os error 2)`, `Not a directory (os error 20)` or `File exists (os error 17)` (daemon.log 16:33, 17:32, 19:20-19:21 UTC), for alpine, debian and the ctrs builder image alike, while other starts around them succeeded; a retry a second later works. setgroups, setgid and setuid do not return those errnos. musl implements set*id with __synccall, which misbehaves in a raw-clone'd child when the parent process has other threads (the constraint fsnotify.rs documents), and the agent runs its usage measurement on a thread (`usage_tx`), so a start that overlaps a measurement is the leading suspect. Not yet reproduced on demand. Observed 2026-12-03 (macOS engine, uptime about 27 hours, several concurrent clients): `docker run --rm --platform linux/arm64 hydrogen/aarch64-builder true` failed with `switch user: Not a directory (os error 20)` on consecutive tries over several minutes, one such start hung for 11 minutes without returning, and three starts at 09:0x then succeeded.
- **Recommendation:** Reproduce by starting containers in a loop while `docker system df` or `docker history` run concurrently against an isolated engine; if confirmed, make the container child switch ids with raw syscalls (SYS_setgroups/setresgid/setresuid, as the child is single-threaded) or move the measurement off a thread, and keep the loop as a regression check.
- **Fix with:** root-cause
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
- **Where:** guest/kernel/build.sh:9 and :23, scripts/ci/kernel-source.sh:15, bench/native/assets.lock (`w6_zlib`, `w7_httpie`), bench/install-ubuntu.sh
- **Problem:** The guest kernel tarball (`linux-$KVER.tar.xz`, 7.3.7 since CTRS-223) is downloaded with no checksum by both the kernel build and the release source-archive step, and its version lives only in `build.sh`. Bench source inputs keep their own pins in `assets.lock` and shell `fetch_verified` calls. `sources.lock.json` and laputa-buildlib now pin the development tools only.
- **Recommendation:** Add the kernel tarball (version, URL, sha256, size, `license: GPL-2.0-only`) to `sources.lock.json`. Fetch it on the host with `buildlib.locks.fetch_input` and mount it into the kernel build container, and read KVER from the lock in `build.sh` and `kernel-source.sh`. Move the bench source pins the same way. Accept: `cargo xtask kernel` and the release workflow's source archive build from the verified tarball, and a corrupted tarball fails with buildlib's size or hash error. The release workflow changes need the owner's go-ahead.
- **Fix with:** single-source-of-truth
- **Effort:** M

### CTRS-81 · P3 · No native Linux Docker reference for kernel-effect cells

- **Area:** tests · reference
- **Where:** tests/compat-semantics.sh:61-68 (`DISK`); tests/release/qualify_release.py linux cell; josh@threadripper
- **Problem:** The devbox reference shares the ctrs guest kernel, so kernel effects (blkio, iocost vs BFQ) are unqualified on ordinary Docker hosts. threadripper now runs Docker Engine 29.9.0 at /run/docker.sock (2026-12-05), and the release qualification's linux cell runs its reference dockerd on that host's kernel. Two gaps remain: threadripper's kernel has no io controller (CTRS-214), so the blkio checks skip; and the suites run inside the cell's privileged containers, whose root is an overlay, so `DISK` stays `/dev/vda` and the device throttle checks fail with `stat /dev/vda: no such file or directory` (seen on the candidate; the reference's container has the same overlay root).
- **Recommendation:** Let the linux cell name the host's root disk to the suite (an environment override of `DISK`, which a privileged container can open), and run the cell's resources and update sections on a host whose kernel has the io controller.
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

### CTRS-224 · P3 · A root chmod of a fresh mode-0200 bind-mount file sometimes gets EACCES

- **Area:** bind mounts · virtiofs
- **Where:** tests/e2e.sh bind-create-0200; guest/kernel/patches/0003, 0011, 0018 (FUSE create/owner paths)
- **Problem:** e2e bind-create-0200 (root chmod of a new mode-0200 file on a Mac bind mount) fails intermittently with EACCES: 1 of 30 trials on the 7.3.7 guest and 6 of 30 on 6.18.58 (CTRS-223 lane, 2026-11-30).
- **Recommendation:** Trace the FUSE requests of a failing trial (permission check against a stale attribute after create) and fix the guest patch or the host's virtiofs answer; keep a looped regression check.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-225 · P3 · Re-creating a name within ~0.5 s of a Mac-side delete fails with ENOENT

- **Area:** bind mounts · virtiofs
- **Where:** guest/kernel/patches/0007 (negative entry timeout), 0012-0016 (watch recovery)
- **Problem:** In a container, creating a file whose name was deleted on the Mac less than about 0.5 s earlier fails with ENOENT: 8 of 8 trials on both 6.18.58 and 7.3.7; 0 of 8 after 1.5 s (CTRS-223 lane, 2026-11-30).
- **Recommendation:** Find the cached negative or stale entry that answers the create and invalidate it on the host change event; add an e2e case for delete-then-create.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-228 · P3 · A container can stay running without starting its command

- **Area:** engine · container startup
- **Where:** ctrs daemon container create/start, Linux guest command launch, docker inspect/top
- **Problem:** On macOS on 2026-12-01 with ctrs build db14ef9, bctl's arm64 `sh kernel/dev/test.sh reaper-race` completed the kernel build, then a `docker run --rm --platform linux/arm64 ... hydrogen/aarch64-builder make -s -C .../kernel/tests/mini_chromium .../fixtures/reaper_race` stalled. The daemon logged container a42f469af89d as started at 19:18:50 UTC. Inspect reported running with the correct make arguments, top showed only `/init`, logs stayed empty, and no fixture output directory appeared. `docker ps`, inspect, top, and logs still responded. Stopping that container ended it at 19:21:39. A fresh builder running `true` and the same bctl gate's retry both started successfully without restarting the engine. One occurrence, launch phase and cause unproven. On native Linux x86-64 on 2026-12-02, Manganese make https-document-service completed its frozen-browser navigation observations and then stalled before executing the candidate. The subsequent docker run --rm of manganese-launch-probe:1, joining the browser PID and network namespaces and running python3 -B /launch/probe.py --close, stayed running for more than four minutes. docker top listed only ctrs-init and logs were empty. The same probe launched with a fresh container name in the same namespaces completed Browser.close. Removing the stalled sidecar released its waiting client with status 137. The full comparison then passed on a bounded rerun. The installed native client and server reported version 0.0.0 without a build revision. The ctrs executable SHA-256 was 67fb0280c1174eff5fce82759a79d6b07b2805c0733155d03e6ae67abaa89354. Whether the Linux and macOS observations share a cause is unproven. On 2026-12-03 the same Linux startup stall recurred with the Manganese 6864129 response-body comparison. The namespace-sharing shutdown sidecar a212843a7a9e had only ctrs-init, PID 23293, one thread with no children, blocked in futex_do_wait before python3 started. The installed ctrs-init SHA-256 was bc5ab228ec2e3f5c8030f09a90c0befa39c2596403fc34218d1dc4da55926f1a. Stopping that sidecar returned 137. An isolated repeat completed all six response-body cases with the same launcher. The specific lock remains unidentified. On 2026-12-03 an ordinary `docker run --rm --network=none alpine@sha256:d56c381f961d307a21b3ca004cf1e3910f106644aefb1f43e654c8a56c4fd395 /bin/true` also stalled: child ctrs-init PID 31949 had one thread and waited in FUTEX_WAIT_PRIVATE before the command, while its parent agent PID 7303 was polling. The waiting address is the musl mallocng lock: disassembly of the installed static PIE placed the captured return address in its size-class allocator and identified that address as its lock. This is a distinct observation from the earlier unexamined sidecar. The agent source starts an allocating thread for UsageQuery despite the raw clone3 launch path requiring a single-threaded parent; whether a UsageQuery overlapped this launch and left the allocator lock held in the child is unproven.
- **Recommendation:** Repeat a short two-container build sequence on an isolated macOS engine with the same bind mounts. Trace the guest handoff from container init to the command. Verify that every start either runs the command or returns a bounded failure that cleans up the container. On native Linux, try make https-document-service in laputa-systems/manganese and isolate the pair of sequential namespace-sharing sidecars. Capture the start and attach events and the init-to-command handoff when the second command fails to start. Reproduce an overlapping usage query and container launch in an isolated agent, and establish whether the child inherits a locked allocator before changing the launch or query path.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-232 · P3 · The guest kernel lacks Yama and AF_UNIX out-of-band data, so Linux-reference syscall tests fail inside containers

- **Area:** guest · kernel
- **Where:** guest/kernel/ctrs.config, guest/kernel/ctrs-16k.config, guest/kernel/ctrs-x86_64.config
- **Problem:** bctl runs its kernel harness's native Linux reference fixtures in a container on the macOS engine (guest kernel 6.18.58). Two fail on the Linux side, not on the kernel under test: `pidns` fails at `prctl(PR_SET_PTRACER)` (EINVAL without CONFIG_SECURITY_YAMA), and `syscall_edges` fails at `sk-unix-recv-oob` (MSG_OOB on AF_UNIX needs CONFIG_AF_UNIX_OOB). Neither option appears in any guest config on main. bctl's main checkout has failed both native references since 2026-12-01, so those rows have no Linux oracle on a Mac.
- **Recommendation:** Enable CONFIG_SECURITY_YAMA (with yama in the LSM list) and CONFIG_AF_UNIX_OOB in all three guest configs, rebuild the guest kernel, and add conformance checks that `prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY)` succeeds and that `send(MSG_OOB)`/`recv(MSG_OOB)` round-trip one byte on a unix stream socketpair. Acceptance: both checks pass in a container, and bctl's `sh kernel/dev/test.sh harness` native `pidns` and `syscall_edges` rows pass on macOS.
- **Fix with:** none
- **Effort:** S

### CTRS-234 · P3 · Buildx cancels large OCI exports after assembling manifests

- **Area:** BuildKit export
- **Where:** docs/compatibility.md (Buildx exporter matrix); laputa-systems/xsh@791af0086996d440976e30e067a6aa38bf64e153:Dockerfile.test
- **Problem:** On the Linux x86-64 ctrs engine with buildx v0.38.0, `docker buildx build --platform linux/amd64,linux/arm64 --provenance=false --output type=oci,dest=export.tar -f Dockerfile.test .` for the pinned XSH Dockerfile reaches manifest export, then exits 130 with `failed to copy: failed to send write: context canceled`. OCI directory export and single-platform amd64 tar export also cancel. A build into the local image store (`--output type=image,name=xsh-test:export`) followed by `docker image save -o export.tar xsh-test:export` produces the complete two-platform image.
- **Recommendation:** Trace cancellation across the BuildKit exporter session after manifest creation and add a conformance case that verifies a complete OCI layout for a large build result. Verify the archived blob digests and platform manifests on success.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-235 · P3 · The OpenRC service kills the daemon 30 s into a shutdown it bounds at 120 s

- **Area:** Linux host · service
- **Where:** examples/openrc/ctrs:16 (`retry="TERM/30/KILL/5"`); crates/ctrs/src/daemon/engine.rs:4645 (`SHUTDOWN_WAIT_CAP`); crates/ctrs/src/service.rs:27 (`SHUTDOWN_SECS`)
- **Problem:** The daemon's shutdown waits each container's stop timeout, up to 120 s, and `ctrs engine stop` waits 150 s for it, but the service sends SIGKILL 30 s after SIGTERM. During the 2026-12-05 upgrade on lisa the first `rc-service ctrs stop`, with 25 containers running, took 54 s and left the containers that were not `--rm` `Exited (255)`: the daemon was most likely killed mid-shutdown, so the agent killed the containers still inside their stop timeouts (the later stops took 15 s). The service also sets `retry` unconditionally, so `/etc/conf.d/ctrs` cannot lengthen it.
- **Recommendation:** Default the service's TERM window to the daemon's own bound plus its teardown, the 150 s `ctrs engine stop` allows (`: "${retry:=TERM/150/KILL/5}"`), so a service stop ends as `ctrs engine stop` does and conf.d can change it. Acceptance: on a Linux host with a container whose stop timeout is 60 s, `rc-service ctrs stop` takes about 60 s, the container records its own exit status rather than 255, and the start after it restarts the containers whose policy asks.
- **Fix with:** none
- **Effort:** S

### CTRS-236 · P4 · A release qualification cell needs more pulls than Docker Hub serves anonymously

- **Area:** tests · release qualification
- **Where:** tests/release/qualify_release.py (fresh candidate and reference engines per cell); tests/e2e.sh, tests/compat-semantics.sh, tests/arm64-build.sh (Docker Hub and public.ecr.aws pulls)
- **Problem:** Each cell starts two empty engines, and each suite pulled its images into both. Docker Hub serves 100 anonymous pulls an hour to an IPv4 address or IPv6 /64, shared by every engine and lane behind it, and public.ecr.aws also answers 429 under load. On 2026-12-05 the qualification of `release-02e67a1` lost the amd64 e2e (414/166/30, 129 rate-limit errors), both runs of the emulation cell's builds, and a macOS and an amd64 semantics run to 429s; a stopped suite counts as unfinished and blocks. `--images` now loads the suites' base images into every engine from one archive pulled once from public.ecr.aws, but the suites' own pull checks (e2e `pull-alpine`, `pull-busybox`, `pull-tag`; semantics `pull-other-architecture`) and the emulation cell's builds (`tests/arm64-build.sh`, outside the harness) still pull from Docker Hub, and no cell has yet been run with `--images` to count them.
- **Recommendation:** Run each cell with `--images` and compare the anonymous budget before and after (development.md). If a cell still needs more than the budget leaves, owner decision: either a read-only Docker Hub token mounted as the cell's DOCKER_CONFIG for both engines, or a docker.io pull-through mirror configured identically in both.
- **Fix with:** none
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

### CTRS-226 · P4 · watch-recovery.sh: inode-identity checks flake and the log check misses messages across an idle sleep

- **Area:** tests · bind mounts
- **Where:** tests/watch-recovery.sh
- **Problem:** The guest-created inode identity checks failed 2 of 2 runs on 6.18.58 and 1 of 5 on 7.3.7; and the degradation-log check reads vm-console.log by byte offset, which the next boot rewrites when the VM idles out during the 200,000-name rename, so it passes only with CTRS_IDLE_SECS=0 (CTRS-223 lane, 2026-11-30). 2026-12-04 (CTRS-230): patch 0018 left every entry a root lookup named stale, including the agent's lookups of host echoes of guest writes, and virtiofs deleted such entries at their last dput, evicting the inode; Apple's server gives a forgotten file a new inode number, so this check's stat and ls -i could disagree. Patch 0020 keeps those inodes; the identity check passed in 3 of 3 watch-recovery.sh runs on it. That is consistent with this flake but does not prove it is the cause.
- **Recommendation:** Root-cause the identity flake; read the log from the daemon's console capture across boots (or hold the VM awake for the test) instead of a byte offset.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-227 · P4 · Recheck conformance fixtures that describe 6.18.58 behaviour on 7.3.7

- **Area:** tests · conformance
- **Where:** conformance/fixtures/netns-localnet.sh:7, conformance/fixtures/README.md:26
- **Problem:** Two conformance fixtures state guest behaviour as observed on Linux 6.18.58; the guest moved to 7.3.7 (CTRS-223) and they were not re-run.
- **Recommendation:** Run the fixtures on the 7.3.7 guest and update the stated behaviour and version.
- **Fix with:** none
- **Effort:** S

