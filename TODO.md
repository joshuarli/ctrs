Prefix: CTRS
Next: 111

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** bench/native/pyramid.py
- **Problem:** Edit passed and W1 Change preflight passes after building host, initramfs, kernel and disk, but perf-gate-ready exits 75 on the busy host, so no timed Change run is qualified.
- **Recommendation:** When perf-gate-ready exits 0, run python3.14 bench/native/pyramid.py run --tier change --name w1-stack, check the gate again immediately after, and close only if the run and gate pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-103 · P2 · Attached docker run --rm keeps only its newest 1 MiB of logs

- **Area:** ctrs · logging
- **Where:** crates/ctrs/src/daemon/logfile.rs keep_in_memory
- **Problem:** A concurrent docker logs of an attached run --rm container returns only the newest 1 MiB; Docker returns everything (D12).
- **Recommendation:** Keep the full log on disk for --rm containers until removal, as Docker does.
- **Fix with:** reference-parity
- **Effort:** S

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

### CTRS-52 · P3 · images reference filter treats a registry port as a tag

- **Area:** ctrs · images
- **Where:** crates/ctrs/src/daemon/api.rs reference_matches
- **Problem:** docker images localhost:5056/filt/x lists nothing on ctrs; Docker 29 lists the image.
- **Recommendation:** Parse the filter with the reference parser so a host:port prefix is not read as a tag.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-53 · P3 · rmi by ID of an image with two tags removes one name

- **Area:** ctrs · images
- **Where:** crates/ctrs/src/daemon/api.rs image delete
- **Problem:** Docker 29 refuses rmi <id> without -f when the image is referenced in multiple repositories, and removes every name with -f; ctrs removes one name.
- **Recommendation:** Match the reference: refuse without force, untag all with force.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-57 · P3 · import refuses bzip2, xz and zstd archives

- **Area:** ctrs · import
- **Where:** crates/ctrs-image/src/archive.rs import decoding
- **Problem:** Docker decodes bzip2 and zstd itself and xz with the xz binary; ctrs refuses them (compat-semantics import-bzip2 fails).
- **Recommendation:** Decide on a vetted decoder dependency (ruzstd is already in ctrs-init) or the guest xz/bzip2 tools, then pass import-bzip2 and add xz/zstd cases.
- **Fix with:** architect
- **Effort:** M

### CTRS-58 · P3 · A failed start leaves the container exited 126/127 without State.Error

- **Area:** ctrs · runtime
- **Where:** crates/ctrs/src/daemon/engine.rs start; ctrs-init container start
- **Problem:** Docker leaves a container whose start failed in created with ExitCode 127/128 and State.Error set; ctrs marks it exited 126/127 with no error.
- **Recommendation:** Record start failures as Docker does, with a compat-semantics case.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-60 · P3 · commit of a never-started container fails with chroot: No such file or directory

- **Area:** ctrs · commit
- **Where:** crates/ctrs/src/daemon/ops.rs commit; ctrs-init layer job
- **Problem:** Docker commits a created container; ctrs fails because its rootfs was never prepared.
- **Recommendation:** Prepare the rootfs (or diff against the image directly) for created containers, with an e2e case.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-64 · P3 · ctrs client info and --help do not list plugins

- **Area:** ctrs client · plugins
- **Where:** crates/ctrs/src/docker_client/plugins.rs; info and help rendering
- **Problem:** Docker lists discovered plugins (with shadowed paths and errors) in docker info and docker --help; ctrs client lists none.
- **Recommendation:** Add a plugin listing to plugins.rs and render it in info and help (C4), checked against Docker CLI 29.10.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-74 · P3 · Engine API 1.47 hides 1.48-1.54 features from clients

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/api.rs version
- **Problem:** Clients negotiate 1.47 with ctrs, so features such as image inspect --platform (1.49) are unavailable (C1 E7).
- **Recommendation:** Raise the advertised API version as each newer field and endpoint is implemented, with per-version tests.
- **Fix with:** architect
- **Effort:** L

### CTRS-75 · P3 · Inspect JSON key order and field set differ from Docker types; image ID is the config digest

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/api.rs inspect rendering
- **Problem:** ctrs emits alphabetical keys and a different field set; Docker 29 containerd store reports the index digest as image ID (C1 E8, E9).
- **Recommendation:** Render inspect through Docker struct field order and set; decide the image ID policy with the root design.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-76 · P3 · ctrs client formatting gaps: images terminal view, struct printing, json re-encoding, image inspect --platform

- **Area:** ctrs client · output
- **Where:** crates/ctrs/src/docker_client/{images,template,value}.rs
- **Problem:** images on a terminal lacks legend, colors and width; templates print structs in map form and json keeps engine key order; image inspect --platform is refused (C1 partials).
- **Recommendation:** Model Docker output types for printing and json; add the terminal view; implement --platform with API 1.49.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-81 · P3 · No native Linux Docker reference for kernel-effect cells

- **Area:** tests · reference
- **Where:** docs/roadmap.md replacement compatibility reference; josh@threadripper
- **Problem:** The devbox reference shares the ctrs guest kernel, so kernel effects (blkio, iocost vs BFQ) are unqualified on ordinary Docker hosts. threadripper answers SSH but its dockerd is stopped and starting it needs root.
- **Recommendation:** Owner: start dockerd on threadripper (or grant a rootless Docker there), then rerun the resources and update sections against it.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-85 · P3 · cp archives drop hard links and extraction does not set directory times

- **Area:** ctrs · archive
- **Where:** ctrs-init archive and extract
- **Problem:** docker cp from ctrs loses hard links and leaves extracted directory mtimes at now; Docker keeps both (C3).
- **Recommendation:** Emit hard links in tar and set directory times after extraction.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-87 · P3 · events lack attach and order die before start

- **Area:** ctrs · events
- **Where:** crates/ctrs/src/daemon/events
- **Problem:** Docker emits attach events and orders start before die; ctrs does not (C3); network events are absent entirely (C4 E28).
- **Recommendation:** Emit Docker event set and order, including network events.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-88 · P3 · TTY container stty fails intermittently with stty: standard input

- **Area:** ctrs · tty
- **Where:** ctrs-init pty setup
- **Problem:** About 1 in 10 runs of a TTY container, stty reports standard input not a tty, with both clients on ctrs (C3).
- **Recommendation:** Root-cause the pty setup race.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-90 · P3 · Network engine gaps from C4: enable_icc refused, connect --driver-opt dropped, null DriverOpts/Aliases, rm in-use lists no endpoints

- **Area:** ctrs · networks
- **Where:** crates/ctrs/src/daemon/api.rs networks
- **Problem:** C4 E11, E13, E14 differ from Docker 29.
- **Recommendation:** Match each against the reference with compat cases.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-91 · P3 · Volume engine gaps from C4: Labels/Options {}, cluster options accepted silently, rm -f of missing volume fails

- **Area:** ctrs · volumes
- **Where:** crates/ctrs/src/daemon/volumes.rs
- **Problem:** C4 E15, E16, E17 differ from Docker 29; E16 is a silent accept.
- **Recommendation:** Refuse cluster-volume options on a non-swarm engine; match the rest.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-92 · P3 · Image transfer engine gaps from C4: pull errors in stream, push notes, history sizes, save layout, import Env, export modes

- **Area:** ctrs · images
- **Where:** crates/ctrs/src/daemon/api.rs images; ctrs-image archive
- **Problem:** C4 E19 to E25 differ from Docker 29 (export misses .dockerenv, dev/*, resolv.conf and carries file-type bits in modes).
- **Recommendation:** Match each, export first.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-93 · P3 · build-cache prune refuses the label filter, breaking system prune --filter label=

- **Area:** ctrs · build
- **Where:** crates/ctrs/src/daemon/api.rs build prune
- **Problem:** C4 E27.
- **Recommendation:** Accept label filters on build cache prune.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-96 · P3 · ctrs client refused or missing: manifest, context create/export/import/rm/update, Hub web login, container prune, search

- **Area:** ctrs client
- **Where:** crates/ctrs/src/docker_client/
- **Problem:** manifest needs a client registry transport over HTTPS (no TLS dependency yet); the others are unimplemented.
- **Recommendation:** Decide the client TLS dependency (architect), then implement manifest; implement the rest against the oracle.
- **Fix with:** architect
- **Effort:** L

### CTRS-99 · P3 · Layers unpack at first use, so an unused image lists no unpacked size

- **Area:** ctrs · images
- **Where:** crates/ctrs-image store; guest layer expansion
- **Problem:** Docker unpacks at pull, so images Size includes unpacked layers immediately; ctrs unpacks at first container use (busybox 1.9MB vs 6.14MB). Unpacking at pull changes pull latency and wakes the VM.
- **Recommendation:** Owner decision: unpack at pull, or report the would-be unpacked size from layer metadata.
- **Fix with:** architect
- **Effort:** M

### CTRS-100 · P3 · Container mount points live in the writable layer; no init layer

- **Area:** ctrs · runtime
- **Where:** ctrs-init rootfs setup
- **Problem:** A fresh container diff shows C /etc and A /etc/resolv.conf and SizeRw is 8192 vs Docker 4096, because ctrs has no init layer for its mount points (with CTRS-36).
- **Recommendation:** Create mount points in a separate init layer as Docker does.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-104 · P3 · commit drops the container --expose, -v and --stop-signal

- **Area:** ctrs · commit
- **Where:** crates/ctrs/src/daemon/ops.rs commit
- **Problem:** Docker gives the new image the container exposed ports, volumes and stop signal; ctrs drops them (D12).
- **Recommendation:** Carry the declared fields into the committed config.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-105 · P3 · A restarted container keeps its previous ExitCode while running

- **Area:** ctrs · runtime
- **Where:** crates/ctrs/src/daemon/engine.rs state
- **Problem:** Docker resets State.ExitCode to 0 on start; ctrs keeps the old code (D12).
- **Recommendation:** Reset on start.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-106 · P3 · exec -d of an unstartable program succeeds; exec -w creates a missing directory

- **Area:** ctrs · exec
- **Where:** crates/ctrs/src/daemon/api.rs exec start; ctrs-init exec
- **Problem:** Docker fails exec -d of a missing program (CLI exits 1) and fails -w /nope with 127 and a chdir error; ctrs succeeds and creates the directory (D12).
- **Recommendation:** Match both against the reference.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-108 · P3 · ctrs-client link missing from xtask linux output and install paths

- **Area:** ctrs · packaging
- **Where:** xtask linux; install docs
- **Problem:** C6 made cargo xtask host create target/release/ctrs-client -> ctrs; xtask linux output and installers do not, so plugin commands fail there (rest of CTRS-66).
- **Recommendation:** Create the link in every build and install path (C5).
- **Fix with:** root-cause
- **Effort:** S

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

### CTRS-44 · P4 · Pull does not fetch the platform attestation manifest

- **Area:** ctrs-image · pull
- **Where:** crates/ctrs-image/src/registry.rs pull
- **Problem:** Docker 29 pulls the attestation manifest for the pulled platform, visible in docker save; ctrs keeps only the platform manifest.
- **Recommendation:** Fetch the attestation manifest that references the pulled platform and keep it under the root.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-45 · P4 · compat-buildx leaves pushed localhost tags in the engine

- **Area:** tests · buildx
- **Where:** tests/compat-buildx.sh inline and authbase cases
- **Problem:** localhost:PORT/compat/inline:v1 and localhost:PORT/compat/authbase:v1 stay after the suite.
- **Recommendation:** Remove them in the cases cleanup.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-46 · P4 · Broken rustdoc link in ctrs-image tags.rs

- **Area:** ctrs-image · docs
- **Where:** crates/ctrs-image/src/tags.rs:3
- **Problem:** The [path] intra-doc link does not resolve.
- **Recommendation:** Point it at the item it names or drop the brackets.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-47 · P4 · docker run of a non-host-only image prints no platform mismatch warning

- **Area:** ctrs · create
- **Where:** crates/ctrs/src/daemon/api.rs container create
- **Problem:** With only linux/amd64 present, Docker 29 warns that the image platform does not match the detected host platform when no --platform was given; ctrs is silent.
- **Recommendation:** Return Docker's warning in the create response Warnings when the resolved platform differs from the host and none was requested.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-48 · P4 · e2e registry wrapper breaks on a PATH entry containing a space

- **Area:** tests · e2e
- **Where:** tests/e2e.sh registry section (R="env ... PATH=$REG/cfg:$PATH $D")
- **Problem:** Word splitting of the R command string splits a PATH entry with a space, causing 9 false failures.
- **Recommendation:** Invoke env with quoted arguments (a function or array) instead of a command string.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-55 · P4 · pull of an unchanged image says Downloaded newer image

- **Area:** ctrs · pull
- **Where:** crates/ctrs/src/daemon/api.rs pull status
- **Problem:** Docker 29 prints Image is up to date for an unchanged pull; ctrs prints Downloaded newer image.
- **Recommendation:** Compare the stored digest before the final status line.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-56 · P4 · image prune reclaimed space counts shared layers

- **Area:** ctrs · images
- **Where:** crates/ctrs/src/daemon/api.rs image prune
- **Problem:** SpaceReclaimed includes layers other images still use.
- **Recommendation:** Count only blobs actually freed.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-61 · P4 · Log timestamps have microsecond resolution

- **Area:** ctrs · logs
- **Where:** crates/ctrs/src/daemon/logfile.rs
- **Problem:** The Mac clock stamps log lines at microsecond resolution; Docker shows nanoseconds.
- **Recommendation:** Stamp in the guest with a nanosecond clock, or document the limit.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-62 · P4 · Start errors carry a run <id>: prefix and guest paths; classic q=1 emits an extra aux line

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/engine.rs start errors; builder.rs
- **Problem:** Error text differs from Docker in prefix and paths (/mnt/mac); classic build with q=1 sends an extra aux message.
- **Recommendation:** Match Docker text and drop the aux line.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-65 · P4 · ctrs client does not run plugin hooks (features.hooks)

- **Area:** ctrs client · plugins
- **Where:** crates/ctrs/src/docker_client/plugins.rs
- **Problem:** Docker CLI 29.10 runs plugin hooks configured under features.hooks after commands; ctrs client ignores them.
- **Recommendation:** Implement the hook protocol from cli-plugins/hooks with oracle cases.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-67 · P4 · Plugins over non-unix endpoints

- **Area:** ctrs client · endpoints
- **Where:** crates/ctrs/src/docker_client/endpoint.rs
- **Problem:** ctrs client refuses non-unix endpoints, so plugins cannot reach tcp or ssh engines as under Docker.
- **Recommendation:** Decide the transport scope for the client before adding tcp/ssh; keep the refusal explicit until then.
- **Fix with:** architect
- **Effort:** M

### CTRS-68 · P4 · Upstream draft: Docker CLI has no cancellation-socket fallback under a long macOS TMPDIR

- **Area:** upstream · docker cli
- **Where:** docker/cli cli-plugins/socket/socket.go (v29.10.0)
- **Problem:** Past the 104-byte sun_path limit the CLI runs plugins without DOCKER_CLI_PLUGIN_SOCKET, ignores the first SIGINT and orphans buildx when it dies. ctrs client falls back to the per-user temp dir (C2).
- **Recommendation:** Keep as an internal upstream draft in a laputa-systems fork per owned-tools; do not post upstream without consent.
- **Fix with:** bug-report
- **Effort:** S

### CTRS-77 · P4 · ctrs client small gaps: config.json error wording, --debug/--log-level, ps size detection, --version revision

- **Area:** ctrs client
- **Where:** crates/ctrs/src/docker_client/
- **Problem:** Go wording for config parse errors, logging output, ps --format size request from evaluated template, and the source revision in --version are not matched.
- **Recommendation:** Close each against the pinned CLI.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-78 · P4 · fluentd option set differs: async-connect accepted, read-timeout refused

- **Area:** ctrs · logging
- **Where:** crates/ctrs/src/daemon/logfile/remote.rs fluentd options
- **Problem:** Docker 29 rejects fluentd-async-connect and accepts fluentd-read-timeout; ctrs does the reverse.
- **Recommendation:** Match Docker 29 option validation.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-79 · P4 · fluentd reconnect backoff doubles instead of fluent-logger schedule

- **Area:** ctrs · logging
- **Where:** crates/ctrs/src/daemon/logfile/remote.rs
- **Problem:** fluent-logger waits retry_wait*floor(1.5^(i-1)), capped at 60 s; ctrs doubles each wait.
- **Recommendation:** Use fluent-logger schedule.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-80 · P4 · Build mirror pull-through reads hold no blob lease

- **Area:** ctrs · build mirror
- **Where:** crates/ctrs/src/daemon/mirror.rs read path
- **Problem:** A FROM of a local image that another build replaces at that moment can lose its blobs mid-build, since the mirror read path takes no lease (D10).
- **Recommendation:** Hold a lease for the image root while serving its manifests and blobs.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-89 · P4 · Engine error wording uses IDs where Docker uses the given name

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/api.rs errors
- **Problem:** Name conflict, kill, rm, cp, rename and in-use volume errors name IDs or differ in text from Docker (C3; C4 E18, E29, E32, E12, E23, E33).
- **Recommendation:** Match Docker error text per endpoint.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-94 · P4 · Ping lacks Swarm header; top ignores ps options; diff shows resolv.conf; daemon logs malformed HTTP request after pulls

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/api.rs
- **Problem:** C4 E10, E31, E30 (with CTRS-36), and an os error 22 log after every pull.
- **Recommendation:** Fix each; root-cause the post-pull log.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-97 · P4 · ctrs client small gaps from C3/C4: run refused flags, compressed cp archives, stats show-all cell, terminal colors, pruneFilters cells

- **Area:** ctrs client
- **Where:** crates/ctrs/src/docker_client/
- **Problem:** --gpus, --use-api-socket, device throttle flags and CDI names are refused; compressed cp archives are not decompressed; some paths have no cell.
- **Recommendation:** Implement and add cells.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-98 · P4 · Client harness: C1 info case flaky on Go map order of Runtimes

- **Area:** tests · client
- **Where:** tests/client/cases.txt info
- **Problem:** Docker prints Runtimes in Go map order, so the oracle output varies.
- **Recommendation:** Declare Runtimes ordering unstable in the case normalization.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-101 · P4 · API request paths are not percent-decoded; bad image names return 404 not 400

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/http.rs routing
- **Problem:** /images/alpine%3A3.23/json returns 404; an unparsable image name returns 404 No such image where Docker returns 400 invalid reference format.
- **Recommendation:** Percent-decode path segments and validate references first.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-102 · P4 · Lanes collide on fixed test ports and share Docker Hub anonymous pull limits

- **Area:** tests
- **Where:** tests/client/run.py (18080), tests/e2e.sh (5055/5056)
- **Problem:** Parallel lanes failed on port conflicts and Docker Hub 429s.
- **Recommendation:** Pick free ports per run and pull fixtures from the ECR Public mirror.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-107 · P4 · Log option validation differs; rotated files not gzipped; local LogPath set

- **Area:** ctrs · logging
- **Where:** crates/ctrs/src/daemon/logfile.rs
- **Problem:** compress is not checked against max-size/max-file, local max-file=1 with compression is not refused, local max-size=0 or max-file=0 is refused where Docker accepts, errors come at create not start, rotated files are not gzipped, and inspect LogPath is set for local (D12).
- **Recommendation:** Match Docker validation timing and rules; gzip rotated files.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-109 · P4 · ctrs client error wording: undecodable config auth silent, JSON syntax errors, unpadded path-stat header

- **Area:** ctrs client
- **Where:** crates/ctrs/src/docker_client/
- **Problem:** Docker warns on an undecodable config.json auth (ctrs treats it as none); Go JSON syntax errors print as serde text; an unpadded path-stat header gets the wrong unexpected EOF text and trailing bytes are not ignored (C6).
- **Recommendation:** Match each against Docker CLI 29.10.0.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-110 · P4 · Client harness scratch: plugins.py needs a short socket root; run.py hardcodes /tmp

- **Area:** tests · client
- **Where:** tests/client/plugins.py, tests/client/run.py
- **Problem:** Socket paths under a worktree .work exceed 104 bytes; run.py writes scratch to /tmp instead of the checkout .work.
- **Recommendation:** Use a short per-run socket dir and TMPDIR-respecting scratch.
- **Fix with:** root-cause
- **Effort:** S

