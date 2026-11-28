Prefix: CTRS
Next: 34
### CTRS-24 · P1 · Image prune ignores label and until filters and deletes every unused image

- **Area:** daemon · images
- **Where:** crates/ctrs/src/daemon/ops.rs image_prune; docs/compatibility.md; tests/ecosystem/testcontainers.py
- **Problem:** POST /images/prune with a filter for a nonexistent label removed 13 images on ctrs and none on Docker 29.5.2. Testcontainers Ryuk cleanup deleted alpine, redis and postgres, and the managed builder image was untagged. Data loss on a routine client path.
- **Recommendation:** Apply the label, label! and until filters exactly as Docker does before removing anything, with a differential test that a non-matching filter removes nothing.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** bench/native/pyramid.py
- **Problem:** Edit passed and W1 Change preflight passes after building host, initramfs, kernel and disk, but perf-gate-ready exits 75 on the busy host, so no timed Change run is qualified.
- **Recommendation:** When perf-gate-ready exits 0, run python3.14 bench/native/pyramid.py run --tier change --name w1-stack, check the gate again immediately after, and close only if the run and gate pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-21 · P2 · Published port shares a Mac port with another engine wildcard listener

- **Area:** daemon · ports
- **Where:** crates/ctrs/src/daemon/ports.rs bind_socket
- **Problem:** macOS lets a specific-address listener share a port with a wildcard one. ctrs -p 127.0.0.1:P:80 beside another engine on *:P binds and takes the loopback traffic, and ctrs -p P:80 beside an OrbStack machine forward on 127.0.0.1:P also binds, so connections split by address. Reproduced with a stand-in Mac listener. Exact-address clashes are already refused with the holder named.
- **Recommendation:** On macOS, before binding, probe the other form of the address (wildcard vs loopback/specific) and refuse with the holder named, as for an exact clash; add a test with a stand-in listener.
- **Fix with:** none
- **Effort:** S

### CTRS-25 · P2 · Archive upload rejects absolute member names with noOverwriteDirNonDir

- **Area:** ctrs-init · copy
- **Where:** crates/ctrs-init/src/linux/copy.rs checked_join and set_pax_xattr
- **Problem:** PUT /containers/{id}/archive?noOverwriteDirNonDir=true with an absolute member such as /run/secrets/envtoken returns 400 "escapes the destination" on ctrs and 200 on Docker, so Compose environment secrets and content configs fail.
- **Recommendation:** Strip the leading slash as tar unpack_in does before the escape check, and apply PAX xattrs to the same joined path; cover it with the compose.py secrets and configs cases.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-26 · P2 · VolumesFrom is never applied

- **Area:** daemon · create
- **Where:** crates/ctrs/src/daemon/api.rs mounts
- **Problem:** HostConfig.VolumesFrom is ignored, so the container starts without the source container mounts; Compose volumes_from fails with cannot open /shared/marker.
- **Recommendation:** Resolve VolumesFrom (with :ro/:rw) to the source container mounts at create, as Docker does, with the compose.py volumes-from-mounts case.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-28 · P2 · Published ports are refused on the bridge gateway from containers

- **Area:** daemon · ports / guest firewall
- **Where:** crates/ctrs/src/daemon/ports.rs; guest firewall
- **Problem:** From a container, 172.17.0.1:<published port> is refused while host.docker.internal answers; Docker answers on the gateway. Testcontainers cannot reach Ryuk without an override.
- **Recommendation:** Accept published ports on the bridge gateway address as Docker does, with the testcontainers.py default-host case.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-33 · P2 · Local image store keeps one platform and drops attestations

- **Area:** images · store
- **Where:** crates/ctrs-image/src/store.rs; crates/ctrs/src/daemon/mirror.rs; crates/ctrs-image/src/registry.rs push; docs/decisions.md (2026-11-28 multi-platform design); tests/compat-buildx.sh
- **Problem:** Docker 29 with the containerd store keeps a multi-platform index, SBOM and provenance locally through build, load, tag, save and push. ctrs keeps one platform per image: such requests are now refused clearly, and buildx automatic provenance is silently dropped from the local copy (kept on push).
- **Recommendation:** Implement the recorded design: store the index and attestation manifests on the image record, make blob GC follow them, replay the stored index on push and save, and honor --platform on create; then flip the refusal cases in tests/compat-buildx.sh to verified.
- **Fix with:** reference-parity
- **Effort:** L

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

### CTRS-27 · P3 · Containers have no /.dockerenv

- **Area:** ctrs-init · rootfs
- **Where:** crates/ctrs-init rootfs setup
- **Problem:** Docker creates an empty /.dockerenv in every container; ctrs does not, so Testcontainers and other tools conclude they are not in a container.
- **Recommendation:** Create an empty /.dockerenv in each container rootfs, with a test.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-29 · P3 · Connection: close and HTTP/1.0 are not honored

- **Area:** daemon · http
- **Where:** crates/ctrs/src/daemon/api.rs serve_requests; http.rs
- **Problem:** After a response to a Connection: close or HTTP/1.0 request the connection stays open for 3 s; Docker closes it.
- **Recommendation:** Close after the response when the request asks for it; conformance/http/connection-close.py checks it.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-30 · P3 · Requests for a newer API version are served

- **Area:** daemon · http
- **Where:** crates/ctrs/src/daemon/http.rs
- **Problem:** GET /v1.99/version returns 200 served as 1.47; Docker returns 400 client version too new.
- **Recommendation:** Reject versions above the maximum with Docker's 400 message, keeping lower versions negotiable, with a test.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-31 · P3 · docker images --filter label= never matches

- **Area:** daemon · images
- **Where:** crates/ctrs/src/daemon/api.rs images
- **Problem:** Label filters match against a null label set, so an image built with the label is not listed.
- **Recommendation:** Match image config labels, with a differential test.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-32 · P3 · Network driver options are ignored

- **Area:** daemon · network
- **Where:** crates/ctrs/src/daemon/network.rs; crates/ctrs-init/src/linux/net.rs
- **Problem:** docker network create -o com.docker.network.driver.mtu=1400 gives MTU 1500 on ctrs and 1400 on Docker; other bridge driver options are likewise unapplied.
- **Recommendation:** Apply the bridge driver options Docker documents or refuse unknown ones, with a differential test.
- **Fix with:** reference-parity
- **Effort:** M

