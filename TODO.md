Prefix: CTRS
Next: 248

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** bench/native/pyramid.py
- **Problem:** Edit passed and W1 Change preflight passes after building host, initramfs, kernel and disk, but perf-gate-ready exits 75 on the busy host, so no timed Change run is qualified.
- **Recommendation:** When perf-gate-ready exits 0, run python3.14 bench/native/pyramid.py run --tier change --name w1-stack, check the gate again immediately after, and close only if the run and gate pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-237 · P2 · Writes the data disk's host-space limit cannot see still abort the guest journal

- **Area:** guest · storage
- **Where:** crates/ctrs-init/src/linux/data_disk.rs (the guard)
- **Problem:** The guest holds the data disk's free clusters to the Mac's free space less 2 GiB (CTRS-233), which bounds new allocations. Two kinds of write escape it. A write into space a container preallocated with `fallocate` needs Mac space that ext4 already counts as used. And when another Mac program takes the last free space faster than the guard's one-second poll, any write the guest has accepted can fail. Either still reaches Virtualization.framework as a virtio-blk I/O error and aborts the journal; the disk then mounts read-only until `ctrs engine repair-disk` (CTRS-231).
- **Recommendation:** Measure how much unwritten-extent space real workloads hold (databases, BuildKit) before choosing between counting it against the headroom and pausing the VM when the Mac's free space falls below a floor. Acceptance: tests/data-disk.sh gains a case that preallocates most of the allowance, fills the Mac volume, writes into the preallocation, and ends with ENOSPC and no journal abort.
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

### CTRS-235 · P3 · The OpenRC service kills the daemon 30 s into a shutdown it bounds at 120 s

- **Area:** Linux host · service
- **Where:** examples/openrc/ctrs:16 (`retry="TERM/30/KILL/5"`); crates/ctrs/src/daemon/engine.rs:4645 (`SHUTDOWN_WAIT_CAP`); crates/ctrs/src/service.rs:27 (`SHUTDOWN_SECS`)
- **Problem:** The daemon's shutdown waits each container's stop timeout, up to 120 s, and `ctrs engine stop` waits 150 s for it, but the service sends SIGKILL 30 s after SIGTERM. During the 2026-12-05 upgrade on lisa the first `rc-service ctrs stop`, with 25 containers running, took 54 s and left the containers that were not `--rm` `Exited (255)`: the daemon was most likely killed mid-shutdown, so the agent killed the containers still inside their stop timeouts (the later stops took 15 s). The service also sets `retry` unconditionally, so `/etc/conf.d/ctrs` cannot lengthen it.
- **Recommendation:** Default the service's TERM window to the daemon's own bound plus its teardown, the 150 s `ctrs engine stop` allows (`: "${retry:=TERM/150/KILL/5}"`), so a service stop ends as `ctrs engine stop` does and conf.d can change it. Acceptance: on a Linux host with a container whose stop timeout is 60 s, `rc-service ctrs stop` takes about 60 s, the container records its own exit status rather than 255, and the start after it restarts the containers whose policy asks.
- **Fix with:** none
- **Effort:** S

### CTRS-244 · P3 · Hairpin to a published port through the gateway fails on Linux when br_netfilter is loaded

- **Area:** networking · Linux host
- **Where:** crates/ctrs-init/src/linux/netlink.rs (bridge_hairpin_masq_rule ~719, forward_filter ~766 and the hairpin note ~277); crates/ctrs/src/daemon/ports.rs
- **Problem:** With br_netfilter loaded on the host, a new network namespace starts with net.bridge.bridge-nf-call-iptables=1, so bridged traffic inside the engine's netns traverses the IP hooks. A container that reaches its own or a sibling's published port through the bridge gateway address then gets no reply: e2e port-gateway-self, port-gateway-udp and port-gateway-udp-self fail on ctrs and pass on Docker 29.5.2 in the same devbox. Reproduced identically on release-29c194f1 and release-772088ff on threadripper (A/B in fresh engine containers), and both pass when bridge-nf-call-iptables is set to 0 inside the engine's netns. release-29c194f1 passed the same cases at 18:20 on 2026-12-05, before br_netfilter was loaded on the host. Engines that run on hosts without br_netfilter (macOS VMs, most Linux hosts) are unaffected.
- **Recommendation:** Make the hairpin path correct with bridge-nf-call-iptables=1: either set net.bridge.bridge-nf-call-iptables/ip6tables to 0 in the engine's own netns at start (it is per-netns since Linux 5.3) or make the postrouting masquerade and the reply path match bridged-and-netfiltered packets. Acceptance: with br_netfilter loaded, the Linux amd64 release cell passes port-gateway-self, port-gateway-udp and port-gateway-udp-self on the candidate.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-245 · P3 · docker-container builder start intermittently fails with EOF on Linux engines

- **Area:** engine · builder
- **Where:** crates/ctrs/src/daemon (container start for buildx_buildkit_* containers)
- **Problem:** `docker buildx create --driver docker-container` followed by a build sometimes fails with `POST /containers/buildx_buildkit_<name>0/start: EOF`. In the Linux amd64 cell of release-772088ff it broke e2e build, build-runs, build-arg and build-cached in one run. Isolated loops in fresh engine containers (12 create/build/rm rounds each) hit it 3 of 24 times on release-29c194f1 and 0 of 19 on release-772088ff, so it predates 772088ff. At the failure the daemon log records no error, the daemon process stays up, and the next builder starts normally.
- **Recommendation:** Reproduce with a create/build/rm loop in a Linux engine container under --cpus 8, capture the server side of the start request (which handler closes the connection without a response), and fix the cause. Acceptance: 50 consecutive loop rounds pass and the daemon logs any start failure it returns.
- **Fix with:** root-cause
- **Effort:** M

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

### CTRS-236 · P4 · A release qualification cell needs more pulls than Docker Hub serves anonymously

- **Area:** tests · release qualification
- **Where:** tests/release/qualify_release.py (fresh candidate and reference engines per cell); tests/e2e.sh, tests/compat-semantics.sh, tests/arm64-build.sh (Docker Hub and public.ecr.aws pulls)
- **Problem:** Each cell starts two empty engines, and each suite pulled its images into both. Docker Hub serves 100 anonymous pulls an hour to an IPv4 address or IPv6 /64, shared by every engine and lane behind it, and public.ecr.aws also answers 429 under load. On 2026-12-05 the qualification of `release-02e67a1` lost the amd64 e2e (414/166/30, 129 rate-limit errors), both runs of the emulation cell's builds, and a macOS and an amd64 semantics run to 429s; a stopped suite counts as unfinished and blocks. `--images` now loads the suites' base images into every engine from one archive. Measured on `release-29c194f1` the same day: with the archive the Docker Hub budget was no longer the limit (threadripper had 99 of 100 left after the whole amd64 cell and 100 after the emulation cell; the macOS cell and an isolated engine's probes and buildx export left 83 on the address m1-max shares). Making the archive hit public.ecr.aws instead: `preload` pulls the 14 images from public.ecr.aws back to back and failed both cells at their first 429 (alpine:3.21 on m1-max, redis:7-alpine on threadripper), within a minute of starting.
- **Recommendation:** Make `preload` retry a public.ecr.aws 429 with a bounded backoff (the 2026-12-05 run made both archives with 5 s between images and up to 5 tries 60 s apart; two images on each host needed one retry), and keep Docker Hub's budget in each cell's report. If a cell still needs more than the budget leaves, owner decision: a read-only Docker Hub token mounted as the cell's DOCKER_CONFIG for both engines, or a docker.io pull-through mirror configured identically in both.
- **Fix with:** none
- **Effort:** S

### CTRS-247 · P4 · Root cannot read a mode-0200 bind file, write a mode-0400 one or create in a mode-0500 bind directory on macOS

- **Area:** guest · kernel · virtiofs
- **Where:** guest/kernel/patches/0023-fuse-virtiofs-open-unreadable-dirs.patch (the directory open it fixes); fs/fuse/file.c fuse_open, fs/fuse/dir.c create, mkdir, unlink and rename paths
- **Problem:** Apple's virtiofs server performs every open and directory change with the access of the Mac user that owns the share, so it refuses what the entry's owner bits deny even when the guest allowed the caller. On `release-772088ff` (2026-12-05, m1-max private engine) root in a container got EACCES reading a file it created with `umask 577`, appending to a mode-0400 file and touching a file in a mode-0500 directory; Linux and Docker allow all three through `CAP_DAC_OVERRIDE`. Patch 0023 covers only listing a directory without owner read (CTRS-238).
- **Recommendation:** Extend 0023's override to `FUSE_OPEN` of a regular file (owner read for a read open, owner write for a write open) and to the directory-changing requests (owner write and search on the parent), keeping its rule that only an access the guest already allowed is retried and only owner bits are added; `fuse_open` can already hold the inode lock for a truncating open, so the file path cannot take it again. Add a `tests/e2e.sh` case for each.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-239 · P4 · SO_RCVTIMEO and SO_SNDTIMEO read back rounded up to the guest's 4 ms tick (HZ=250)

- **Area:** guest · kernel
- **Where:** guest/kernel/ctrs.config (CONFIG_HZ, unset so 250); xtask/src/main.rs guest_kernel_leaves_out_unpromoted_options (CONFIG_HZ_1000)
- **Problem:** Linux stores socket timeouts in jiffies and rounds up, so on the guest a 50,000 us SO_RCVTIMEO reads back as 52,000 us (python:3.13-alpine on a 7.3.7 guest, 2026-12-05). Kernels built with HZ=100 or HZ=1000 read it back exactly. bctl's native syscall_edges reference checks the exact value (`sk-unix-rcvtimeo-eagain`), so it fails on the macOS engine once CTRS-232's AF_UNIX OOB check passes. The same fixture also fails 22 checks by design: AF_VSOCK sockets and the always-on seccomp boundary filter (`sc-get-seccomp-0`, `vs-*`), which are ctrs's security boundary and stay.
- **Recommendation:** Owner decision: keep HZ=250 (Debian's arm64 default; CONFIG_HZ_1000 was rejected for the guest and needs a new recorded decision) and have bctl's fixture accept a tick-rounded timeout, or select HZ=100 or HZ=1000 with a measured cost. Either way bctl's syscall_edges native row also needs its vsock and seccomp-mode rows taken out of the macOS run.
- **Fix with:** none
- **Effort:** S

### CTRS-240 · P4 · e2e port-relays-counted fails on every Linux ctrs engine because it ignores the direct relay path

- **Area:** tests · e2e
- **Where:** tests/e2e.sh:153 (relay_counts reads nat_leg, vmnet, vsock and host_bound only) and :579-588; tests/lib/relay_paths.py; crates/ctrs/src/daemon/ports.rs:888 (a Linux host counts every published connection as published.direct)
- **Problem:** On a Linux host ctrs carries published ports itself and counts them under `published.direct`, which `relay_counts` never reads, so `port-relays-counted` sees `0 counted (vsock=0 nat_leg=0 vmnet=0 host_vsock=0 host_nat=0), want >= 70` and fails on every Linux ctrs engine. Docker skips it (not ctrs), so `qualify_release.py linux` reports it as a blocker: the Linux amd64 cell of `release-29c194f1` on 2026-12-05 (e2e candidate 585/1/30). The macOS cell passes it (75 counted, nat_leg=72, vsock=3).
- **Recommendation:** Read `published.direct` in `relay_counts` and, on a Linux host, require the published-port connections there (or gate the check on `$MAC_VM` and add a Linux one). Acceptance: the Linux amd64 cell's e2e candidate passes `port-relays-counted`, and the macOS cell still does.
- **Fix with:** none
- **Effort:** S

### CTRS-241 · P4 · docker info NCPU is the engine's cgroup CPU quota, not the CPUs containers can use

- **Area:** engine · Linux host
- **Where:** crates/ctrs/src/daemon/engine.rs:77 (max_cpus: std::thread::available_parallelism); crates/ctrs/src/daemon/api.rs:556 (NCPU)
- **Problem:** `available_parallelism` divides the cgroup's cpu.max quota, so an engine running under a CPU quota reports that many CPUs while its containers' cpuset is every CPU of the host. In the Linux amd64 release cell (engine container `--cpus 8` on 32-core threadripper) ctrs reports NCPU 8 and Docker reports 32 (Go's runtime.NumCPU counts the affinity mask), so semantics `update-before` wants cpuset `0-7` and gets `0-31` on ctrs only. Seen in the cells of `release-02e67a1` and `release-29c194f1`; engines on the hosts themselves run without a quota and are unaffected.
- **Recommendation:** On Linux count the CPUs in the daemon's affinity mask (sched_getaffinity), as Docker does, for NCPU and the default container CPU count. Acceptance: in the Linux amd64 cell `update-before` passes on the candidate with the engine container still limited to 8 CPUs.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-242 · P4 · The image identity checks depend on Docker's builder having fetched the base image from Docker Hub

- **Area:** tests · release qualification
- **Where:** tests/compat-semantics.sh:3184-3212 (api-images-manifest-identity-1.54, api-image-identity-1.53); tests/release/qualify_release.py (--images)
- **Problem:** With `--images` the suites' alpine:3.23 is loaded, not pulled, so neither engine records a docker.io pull source for it. Docker's BuildKit then resolves `FROM alpine:3.23` from Docker Hub during the suite's build sections and labels the engine's content, which gives the image `Identity.Pull` docker.io/library/alpine; ctrs's builder keeps its own content store and leaves the engine's image untouched. Shown on 2026-12-05 against Docker 29.5.2 and `release-29c194f1`: after load both report `Identity: null`, after a classic build both still null, after `docker buildx build` Docker reports docker.io/library/alpine and ctrs null. Both checks therefore fail on the candidate only and `qualify_release.py` reports them as blockers in the macOS and amd64 cells, although a pulled image passes them on both engines.
- **Recommendation:** Owner decision: either make the API section pull `$I` from `$PULL_HOST` before the identity checks, so they test a pull's identity and not a build's side effect (one Docker Hub pull per engine), or record a builder-resolved base image's source on the engine's content as Docker does. Acceptance: with `--images` both checks agree on the candidate and the reference.
- **Fix with:** none
- **Effort:** S

### CTRS-243 · P4 · The restarting-* semantics checks race the restart count

- **Area:** tests · compat-semantics
- **Where:** tests/compat-semantics.sh:1310-1317 and 1359-1365 (restarting-stop, restarting-stop-for-good, restarting-kill-for-good, restarting-kill-stop-signal-calls-off)
- **Problem:** Each check reads RestartCount of a container that exits 3 under `--restart always`, then stops or kills it and expects exactly that count; a restart landing between the read and the stop makes the count one higher. On 2026-12-05 the release-29c194f1 amd64 full-suite run failed restarting-kill-stop-signal-calls-off on the candidate (`exited 3`, want `exited 2`), and in three reruns of the `state` section per engine the candidate passed all three while Docker 29.5.2 failed restarting-stop (`running`, want `restarting`), restarting-stop-for-good and restarting-kill-for-good (`exited 4`, want `exited 3`) once.
- **Recommendation:** Make the checks hold regardless of the scheduler: read the count after the stop or kill has settled and compare it with the count before (no restart after), or pause the restart loop by a long `--restart on-failure` backoff before reading it. Acceptance: 20 runs of the `state` section pass on both engines.
- **Fix with:** none
- **Effort:** S

### CTRS-246 · P4 · The fluentd-forward semantics check fails when the message bytes contain a single quote

- **Area:** tests · compat-semantics
- **Where:** tests/compat-semantics.sh:577-584 (fluentd-forward)
- **Problem:** The check reads the record through Python's repr of the msgpack bytes and expects the prefix `b'` before the container id. When the payload contains a `'`, repr switches to `b"`, and the check fails although the log was forwarded correctly. Seen once on the macOS cell of release-772088ff (candidate only, by chance of the generated id and payload).
- **Recommendation:** Decode the bytes and match on the decoded text rather than on repr quoting. Acceptance: the check passes for payloads containing ' and " and still fails when the record is missing or carries the wrong container id.
- **Fix with:** root-cause
- **Effort:** S

