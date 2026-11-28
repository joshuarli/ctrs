Prefix: CTRS
Next: 42

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** bench/native/pyramid.py
- **Problem:** Edit passed and W1 Change preflight passes after building host, initramfs, kernel and disk, but perf-gate-ready exits 75 on the busy host, so no timed Change run is qualified.
- **Recommendation:** When perf-gate-ready exits 0, run python3.14 bench/native/pyramid.py run --tier change --name w1-stack, check the gate again immediately after, and close only if the run and gate pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-33 · P2 · Local image store keeps one platform and drops attestations

- **Area:** images · store
- **Where:** crates/ctrs-image/src/store.rs; crates/ctrs/src/daemon/mirror.rs; crates/ctrs-image/src/registry.rs push; docs/decisions.md (2026-11-28 multi-platform design); tests/compat-buildx.sh
- **Problem:** Docker 29 with the containerd store keeps a multi-platform index, SBOM and provenance locally through build, load, tag, save and push. ctrs keeps one platform per image: such requests are now refused clearly, and buildx automatic provenance is silently dropped from the local copy (kept on push).
- **Recommendation:** Implement the recorded design: store the index and attestation manifests on the image record, make blob GC follow them, replay the stored index on push and save, and honor --platform on create; then flip the refusal cases in tests/compat-buildx.sh to verified.
- **Fix with:** reference-parity
- **Effort:** L

### CTRS-38 · P2 · host.docker.internal stops answering on the vsock fallback after a port is published

- **Area:** daemon · host relay
- **Where:** crates/ctrs/src/daemon/ports.rs; host relay vsock path
- **Problem:** When the daemon binary lacks macOS Local Network access, host traffic uses vsock; on that path host.docker.internal stops answering once any port has been published and stays broken after the container is removed. Reproduced on main 791b8fc alone by the D4 lane.
- **Recommendation:** Reproduce with a daemon lacking Local Network access, find where publishing changes the host-relay path, fix it, and add a regression test.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-40 · P2 · Multi-platform default-driver builds get the local single-platform pull for every platform

- **Area:** ctrs · build mirror
- **Where:** crates/ctrs/src/daemon/mirror.rs (manifest GET answers a local pull); ctrs-image pull keeps one platform
- **Problem:** A FROM of an image pulled locally for one platform is served by the build mirror as a single manifest, which BuildKit accepts for every platform: the amd64 child of a two-platform build gets arm64 alpine (same layer in both children). Docker resolves each platform from the registry index.
- **Recommendation:** Keep the registry index as the root on pull, serve that index from the mirror, and let absent children fall through to the registry; test with compat-buildx multiplatform-image run --platform linux/amd64.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-41 · P2 · buildx cancel: the interrupted client never exits after SIGINT

- **Area:** ctrs · buildkit session
- **Where:** crates/ctrs/src/daemon/buildgrpc.rs and the /session hijack; tests/compat-buildx.sh cancel
- **Problem:** compat-buildx cancel fails on both the default and container drivers at d61f610 and later: after SIGINT the buildx client keeps running instead of exiting, where Docker cancels the solve and the client exits. It passed at d670da8.
- **Recommendation:** Bisect d670da8..d61f610, find which side holds the session or solve stream open after the client cancels, and fix it with the cancel case as the regression.
- **Fix with:** root-cause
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

### CTRS-23 · P3 · Some daemon state ignores CTRS_DATA_DIR and CTRS_STATE_DIR

- **Area:** daemon · config
- **Where:** crates/ctrs/src/daemon/mod.rs state_dir
- **Problem:** build-mirror-token, proxy.json, builder.json and the stopped marker always live in ~/.local/share/ctrs, so engines with private data roots share them.
- **Recommendation:** Derive them from the engine's own state directory and add a test running two engines with distinct roots.
- **Fix with:** none
- **Effort:** S

### CTRS-34 · P3 · Remote log drivers drop lines where Docker blocks

- **Area:** daemon · logging
- **Where:** crates/ctrs/src/daemon/logfile/remote.rs; docs/decisions.md 2026-11-28 logging
- **Problem:** In Docker's default blocking log mode a slow syslog, gelf or fluentd destination blocks the container's writes; ctrs drops lines instead, so logs are lost where Docker would apply back-pressure. Only mode=non-blocking drops in Docker.
- **Recommendation:** Block the container stream in mode=blocking as Docker does, keep dropping only in mode=non-blocking with max-buffer-size, and add a slow-receiver test.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-35 · P3 · Guest kernel lacks io.weight and io.max

- **Area:** guest kernel
- **Where:** guest/kernel/ctrs.config (BLK_CGROUP_IOCOST, BLK_DEV_THROTTLING); tests/compat-semantics.sh blkio-*
- **Problem:** BlkioWeight and device bps/iops limits fail at start because the guest cgroup has no io.weight or io.max; a stock distribution kernel has both, so Docker there applies them.
- **Recommendation:** Enable CONFIG_BLK_CGROUP_IOCOST and CONFIG_BLK_DEV_THROTTLING, then flip the blkio cases in compat-semantics.sh to expect the limits in effect.
- **Fix with:** none
- **Effort:** S

### CTRS-37 · P3 · UDP published ports and hairpin traffic do not answer at the bridge gateway

- **Area:** ctrs-init · networking
- **Where:** crates/ctrs-init/src/linux/agent.rs (VM-mode UDP Publish refused); netlink.rs create_veth (no hairpin mode)
- **Problem:** Since CTRS-28, TCP ports published on all addresses answer from containers at the gateway, but UDP publishes do not, and a container cannot reach its own published port through the gateway; Docker answers both.
- **Recommendation:** Accept VM-mode UDP Publish from the bridges and set hairpin mode on bridge ports, with gateway tests for both.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-36 · P4 · docker diff lists the /etc mount points

- **Area:** ctrs-init · copy
- **Where:** crates/ctrs-init/src/linux/copy.rs layer_job
- **Problem:** docker diff reports /etc and /etc/resolv.conf, which Docker hides as engine-managed mounts.
- **Recommendation:** Exclude engine-managed mount points from diff as /.dockerenv is, with a test.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-39 · P4 · Bridge options other than MTU are refused instead of applied

- **Area:** daemon · network
- **Where:** crates/ctrs/src/daemon/network.rs check_driver_options; engine.rs; ctrs-init netlink.rs
- **Problem:** bridge.name, enable_icc=false, enable_ip_masquerade=false and host_binding_ipv4 are refused when not default; Docker applies them.
- **Recommendation:** Apply each through the network attach options and the guest firewall, with differential tests.
- **Fix with:** reference-parity
- **Effort:** M

