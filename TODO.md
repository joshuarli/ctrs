Prefix: CTRS
Next: 241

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

### CTRS-218 · P3 · docker load re-points a name to a rootless record when manifest.json names another platform than index.json

- **Area:** engine · images
- **Where:** crates/ctrs-image/src/archive.rs load_inner (the roots.iter().find(config_digest) fallback in the manifest.json loop)
- **Problem:** Loading an archive carrying both index.json and a manifest.json whose entry names a different platform than the archive's host-platform record (for example a multi-platform docker save taken on another architecture) re-points the name to a rootless record built from that config, losing the index root: image inspect reports that platform with Descriptor = its manifest and no Manifests. Found by the CTRS-194 lane.
- **Recommendation:** Prefer the index root for a name both files give; add a load test with a two-platform archive saved on the other architecture.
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

### CTRS-232 · P3 · The guest kernel lacks Yama and AF_UNIX out-of-band data, so Linux-reference syscall tests fail inside containers

- **Area:** guest · kernel
- **Where:** guest/kernel/ctrs.config, guest/kernel/ctrs-16k.config, guest/kernel/ctrs-x86_64.config
- **Problem:** bctl runs its kernel harness's native Linux reference fixtures in a container on the macOS engine (guest kernel 6.18.58). Two fail on the Linux side, not on the kernel under test: `pidns` fails at `prctl(PR_SET_PTRACER)` (EINVAL without CONFIG_SECURITY_YAMA), and `syscall_edges` fails at `sk-unix-recv-oob` (MSG_OOB on AF_UNIX needs CONFIG_AF_UNIX_OOB). Neither option appears in any guest config on main. bctl's main checkout has failed both native references since 2026-12-01, so those rows have no Linux oracle on a Mac.
- **Recommendation:** Enable CONFIG_SECURITY_YAMA (with yama in the LSM list) and CONFIG_AF_UNIX_OOB in all three guest configs, rebuild the guest kernel, and add conformance checks that `prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY)` succeeds and that `send(MSG_OOB)`/`recv(MSG_OOB)` round-trip one byte on a unix stream socketpair. Acceptance: both checks pass in a container, and bctl's `sh kernel/dev/test.sh harness` native `pidns` and `syscall_edges` rows pass on macOS.
- **Fix with:** none
- **Effort:** S

### CTRS-235 · P3 · The OpenRC service kills the daemon 30 s into a shutdown it bounds at 120 s

- **Area:** Linux host · service
- **Where:** examples/openrc/ctrs:16 (`retry="TERM/30/KILL/5"`); crates/ctrs/src/daemon/engine.rs:4645 (`SHUTDOWN_WAIT_CAP`); crates/ctrs/src/service.rs:27 (`SHUTDOWN_SECS`)
- **Problem:** The daemon's shutdown waits each container's stop timeout, up to 120 s, and `ctrs engine stop` waits 150 s for it, but the service sends SIGKILL 30 s after SIGTERM. During the 2026-12-05 upgrade on lisa the first `rc-service ctrs stop`, with 25 containers running, took 54 s and left the containers that were not `--rm` `Exited (255)`: the daemon was most likely killed mid-shutdown, so the agent killed the containers still inside their stop timeouts (the later stops took 15 s). The service also sets `retry` unconditionally, so `/etc/conf.d/ctrs` cannot lengthen it.
- **Recommendation:** Default the service's TERM window to the daemon's own bound plus its teardown, the 150 s `ctrs engine stop` allows (`: "${retry:=TERM/150/KILL/5}"`), so a service stop ends as `ctrs engine stop` does and conf.d can change it. Acceptance: on a Linux host with a container whose stop timeout is 60 s, `rc-service ctrs stop` takes about 60 s, the container records its own exit status rather than 255, and the start after it restarts the containers whose policy asks.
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

### CTRS-236 · P4 · A release qualification cell needs more pulls than Docker Hub serves anonymously

- **Area:** tests · release qualification
- **Where:** tests/release/qualify_release.py (fresh candidate and reference engines per cell); tests/e2e.sh, tests/compat-semantics.sh, tests/arm64-build.sh (Docker Hub and public.ecr.aws pulls)
- **Problem:** Each cell starts two empty engines, and each suite pulled its images into both. Docker Hub serves 100 anonymous pulls an hour to an IPv4 address or IPv6 /64, shared by every engine and lane behind it, and public.ecr.aws also answers 429 under load. On 2026-12-05 the qualification of `release-02e67a1` lost the amd64 e2e (414/166/30, 129 rate-limit errors), both runs of the emulation cell's builds, and a macOS and an amd64 semantics run to 429s; a stopped suite counts as unfinished and blocks. `--images` now loads the suites' base images into every engine from one archive. Measured on `release-29c194f1` the same day: with the archive the Docker Hub budget was no longer the limit (threadripper had 99 of 100 left after the whole amd64 cell and 100 after the emulation cell; the macOS cell and an isolated engine's probes and buildx export left 83 on the address m1-max shares). Making the archive hit public.ecr.aws instead: `preload` pulls the 14 images from public.ecr.aws back to back and failed both cells at their first 429 (alpine:3.21 on m1-max, redis:7-alpine on threadripper), within a minute of starting.
- **Recommendation:** Make `preload` retry a public.ecr.aws 429 with a bounded backoff (the 2026-12-05 run made both archives with 5 s between images and up to 5 tries 60 s apart; two images on each host needed one retry), and keep Docker Hub's budget in each cell's report. If a cell still needs more than the budget leaves, owner decision: a read-only Docker Hub token mounted as the cell's DOCKER_CONFIG for both engines, or a docker.io pull-through mirror configured identically in both.
- **Fix with:** none
- **Effort:** S

### CTRS-237 · P4 · e2e port-relays-counted fails on every Linux ctrs engine because it ignores the direct relay path

- **Area:** tests · e2e
- **Where:** tests/e2e.sh:153 (relay_counts reads nat_leg, vmnet, vsock and host_bound only) and :579-588; tests/lib/relay_paths.py; crates/ctrs/src/daemon/ports.rs:888 (a Linux host counts every published connection as published.direct)
- **Problem:** On a Linux host ctrs carries published ports itself and counts them under `published.direct`, which `relay_counts` never reads, so `port-relays-counted` sees `0 counted (vsock=0 nat_leg=0 vmnet=0 host_vsock=0 host_nat=0), want >= 70` and fails on every Linux ctrs engine. Docker skips it (not ctrs), so `qualify_release.py linux` reports it as a blocker: the Linux amd64 cell of `release-29c194f1` on 2026-12-05 (e2e candidate 585/1/30). The macOS cell passes it (75 counted, nat_leg=72, vsock=3).
- **Recommendation:** Read `published.direct` in `relay_counts` and, on a Linux host, require the published-port connections there (or gate the check on `$MAC_VM` and add a Linux one). Acceptance: the Linux amd64 cell's e2e candidate passes `port-relays-counted`, and the macOS cell still does.
- **Fix with:** none
- **Effort:** S

### CTRS-238 · P4 · docker info NCPU is the engine's cgroup CPU quota, not the CPUs containers can use

- **Area:** engine · Linux host
- **Where:** crates/ctrs/src/daemon/engine.rs:77 (max_cpus: std::thread::available_parallelism); crates/ctrs/src/daemon/api.rs:556 (NCPU)
- **Problem:** `available_parallelism` divides the cgroup's cpu.max quota, so an engine running under a CPU quota reports that many CPUs while its containers' cpuset is every CPU of the host. In the Linux amd64 release cell (engine container `--cpus 8` on 32-core threadripper) ctrs reports NCPU 8 and Docker reports 32 (Go's runtime.NumCPU counts the affinity mask), so semantics `update-before` wants cpuset `0-7` and gets `0-31` on ctrs only. Seen in the cells of `release-02e67a1` and `release-29c194f1`; engines on the hosts themselves run without a quota and are unaffected.
- **Recommendation:** On Linux count the CPUs in the daemon's affinity mask (sched_getaffinity), as Docker does, for NCPU and the default container CPU count. Acceptance: in the Linux amd64 cell `update-before` passes on the candidate with the engine container still limited to 8 CPUs.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-239 · P4 · The image identity checks depend on Docker's builder having fetched the base image from Docker Hub

- **Area:** tests · release qualification
- **Where:** tests/compat-semantics.sh:3184-3212 (api-images-manifest-identity-1.54, api-image-identity-1.53); tests/release/qualify_release.py (--images)
- **Problem:** With `--images` the suites' alpine:3.23 is loaded, not pulled, so neither engine records a docker.io pull source for it. Docker's BuildKit then resolves `FROM alpine:3.23` from Docker Hub during the suite's build sections and labels the engine's content, which gives the image `Identity.Pull` docker.io/library/alpine; ctrs's builder keeps its own content store and leaves the engine's image untouched. Shown on 2026-12-05 against Docker 29.5.2 and `release-29c194f1`: after load both report `Identity: null`, after a classic build both still null, after `docker buildx build` Docker reports docker.io/library/alpine and ctrs null. Both checks therefore fail on the candidate only and `qualify_release.py` reports them as blockers in the macOS and amd64 cells, although a pulled image passes them on both engines.
- **Recommendation:** Owner decision: either make the API section pull `$I` from `$PULL_HOST` before the identity checks, so they test a pull's identity and not a build's side effect (one Docker Hub pull per engine), or record a builder-resolved base image's source on the engine's content as Docker does. Acceptance: with `--images` both checks agree on the candidate and the reference.
- **Fix with:** none
- **Effort:** S

### CTRS-240 · P4 · The restarting-* semantics checks race the restart count

- **Area:** tests · compat-semantics
- **Where:** tests/compat-semantics.sh:1310-1317 and 1359-1365 (restarting-stop, restarting-stop-for-good, restarting-kill-for-good, restarting-kill-stop-signal-calls-off)
- **Problem:** Each check reads RestartCount of a container that exits 3 under `--restart always`, then stops or kills it and expects exactly that count; a restart landing between the read and the stop makes the count one higher. On 2026-12-05 the release-29c194f1 amd64 full-suite run failed restarting-kill-stop-signal-calls-off on the candidate (`exited 3`, want `exited 2`), and in three reruns of the `state` section per engine the candidate passed all three while Docker 29.5.2 failed restarting-stop (`running`, want `restarting`), restarting-stop-for-good and restarting-kill-for-good (`exited 4`, want `exited 3`) once.
- **Recommendation:** Make the checks hold regardless of the scheduler: read the count after the stop or kill has settled and compare it with the count before (no restart after), or pause the restart loop by a long `--restart on-failure` backoff before reading it. Acceptance: 20 runs of the `state` section pass on both engines.
- **Fix with:** none
- **Effort:** S

