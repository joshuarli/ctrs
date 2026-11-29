Prefix: CTRS
Next: 152

### CTRS-11 · P2 · Bench: audit and prove the pyramid

- **Area:** bench
- **Where:** bench/native/pyramid.py
- **Problem:** Edit passed and W1 Change preflight passes after building host, initramfs, kernel and disk, but perf-gate-ready exits 75 on the busy host, so no timed Change run is qualified.
- **Recommendation:** When perf-gate-ready exits 0, run python3.14 bench/native/pyramid.py run --tier change --name w1-stack, check the gate again immediately after, and close only if the run and gate pass.
- **Fix with:** deslop
- **Effort:** M

### CTRS-147 · P2 · Promote ctrs to the owner docker engine and client on macOS and Linux

- **Area:** client · install · fleet
- **Where:** ~/usr/bin docker shim; stuff fleet/policy/owned-tools.toml; ~/.agents instructions; docs/install.md
- **Problem:** Owner direction 2026-11-29: when ctrs client is done (C5 trial passes and C10 lands), ctrs becomes the owner official Docker engine and client on macOS and Linux. Today docker on PATH resolves to ~/.local/share/sentry-devenv/bin/docker, ahead of OrbStack xbin, and agents assume stock Docker.
- **Recommendation:** (1) A docker shim in ~/usr/bin that re-execs `ctrs client` with ctrs configuration (selects the ctrs engine as Docker endpoint precedence allows, never editing config.json silently), on macOS and Linux, placed ahead of sentry-devenv and OrbStack on PATH. (2) Owned-tool help: `docker --help` ends by naming joshuarli/ctrs and stating it is a custom Docker implementation, not Docker; register docker under ctrs in stuff owned-tools.toml so which.py reports owned. (3) Agent instructions in ~/.agents and ~/usr state that docker is ctrs, where its gaps are recorded (docs/compatibility.md, docs/client-compatibility.md), and to file gaps in ctrs. (4) Keep OrbStack reachable as the explicit fallback until the replacement milestone passes.
- **Fix with:** orchestrate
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
- **Problem:** ctrs emits alphabetical keys and a different field set; Docker 29 containerd store reports the index digest as image ID (C1 E8, E9). The C5b trial (2026-11-29) also saw image inspect return `"Variant": ""` where Docker omits the key (`crates/ctrs/src/daemon/api.rs:644`).
- **Recommendation:** Render inspect through Docker struct field order and set; decide the image ID policy with the root design.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-81 · P3 · No native Linux Docker reference for kernel-effect cells

- **Area:** tests · reference
- **Where:** docs/roadmap.md replacement compatibility reference; josh@threadripper
- **Problem:** The devbox reference shares the ctrs guest kernel, so kernel effects (blkio, iocost vs BFQ) are unqualified on ordinary Docker hosts. threadripper answers SSH but its dockerd is stopped and starting it needs root.
- **Recommendation:** Owner: start dockerd on threadripper (or grant a rootless Docker there), then rerun the resources and update sections against it.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-99 · P3 · Layers unpack at first use, so an unused image lists no unpacked size

- **Area:** ctrs · images
- **Where:** crates/ctrs-image store; guest layer expansion
- **Problem:** Docker unpacks at pull, so images Size includes unpacked layers immediately; ctrs unpacks at first container use (busybox 1.9MB vs 6.14MB). Unpacking at pull changes pull latency and wakes the VM.
- **Recommendation:** Owner decision: unpack at pull, or report the would-be unpacked size from layer metadata.
- **Fix with:** architect
- **Effort:** M

### CTRS-127 · P3 · /info reports Swarm.LocalNodeState empty instead of inactive

- **Area:** engine · info
- **Where:** daemon /info handler
- **Problem:** Docker reports Swarm.LocalNodeState "inactive"; ctrs returns an empty string, so docker info prints "Swarm:" with nothing after it (C8).
- **Recommendation:** Report "inactive" like Docker when no swarm is configured.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-137 · P3 · aarch64 musl clippy fails on deprecated libc::time_t in the ctrs crate

- **Area:** build · lint
- **Where:** daemon/time.rs, daemon/logfile/remote.rs, docker_client/{commands/tar,format,units}.rs
- **Problem:** clippy -D warnings for the aarch64 musl target fails on 6 deprecated libc::time_t uses in the ctrs crate (D17, pre-existing at 28c2a4e); AGENTS.md says that target lints clean.
- **Recommendation:** Replace the time_t uses with the types libc now recommends, then keep the aarch64 clippy run in lane proof.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-148 · P3 · manifest ignores /etc/docker/certs.d registry CA and client certificates

- **Area:** client · registry
- **Where:** docker_client/registry_client.rs
- **Problem:** Docker reads /etc/docker/certs.d/HOST for a registry CA and client certificate; ctrs client manifest does not (C10). No oracle cell exists because Docker reads only that root-owned directory.
- **Recommendation:** Read certs.d as Docker does and test with a private TLS registry whose CA is only there.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-149 · P3 · Client registry requests have no HTTP(S)_PROXY support

- **Area:** client · registry
- **Where:** ctrs-image http_client, docker_client manifest
- **Problem:** Go sends manifest requests through HTTPS_PROXY/HTTP_PROXY; ctrs refuses them with a message because its HTTPS stack has no proxy support (C10). The engine also ignores proxy settings.
- **Recommendation:** Add CONNECT proxy support to the shared HTTPS client, honoring NO_PROXY as Go does.
- **Fix with:** reference-parity
- **Effort:** M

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

### CTRS-62 · P4 · Start errors show guest paths; classic q=1 emits an extra aux line

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/engine.rs start errors; builder.rs
- **Problem:** Error text shows guest paths (/mnt/mac) where Docker shows host paths; classic build with q=1 sends an extra aux message. D17 removed the run <id>: prefix.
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

### CTRS-114 · P4 · State and commit details: FinishedAt cleared on restart, commit history text, Env order, prune reclaimed 0

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/
- **Problem:** FinishedAt is cleared when a container starts again (Docker keeps it); commit history reads docker commit ID (Docker records the joined Cmd); Config.Env lists image variables first (Docker lists the container own first); container prune SpaceReclaimed is always 0 (D13).
- **Recommendation:** Match each.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-115 · P4 · compat-semantics ulimit-inspect-none and image-in-use-mark depend on the invoking shell

- **Area:** tests · compat
- **Where:** tests/compat-semantics.sh
- **Problem:** docker create run from sh -c reports Ulimits [] while from zsh reports null, failing both engines the same way (D13).
- **Recommendation:** Make the cases independent of the invoking shell environment.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-120 · P4 · container prune reports 0B; stats -a shows -- for stopped container names

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/api.rs
- **Problem:** C7 E43 and E44 differ from Docker 29.
- **Recommendation:** Report reclaimed space and names as Docker does.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-125 · P4 · D15 small gaps: cp out dir names, error body newline, s390x platform, history rows, empty import, network inspect fields, pull network wording

- **Area:** ctrs · api
- **Where:** crates/ctrs/src/daemon/
- **Problem:** cp out names directories without the trailing slash; JSON error bodies lack the trailing newline; pull --platform linux/s390x is refused; history base rows show <missing> and the top row one tag; importing an empty file is refused; network inspect MacAddress, DNSNames and EndpointID differ; pull network failures use ctrs wording (D15).
- **Recommendation:** Match each against Docker 29.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-126 · P4 · compat-semantics events-network-stopped is order-dependent on the reference

- **Area:** tests · compat
- **Where:** tests/compat-semantics.sh events section
- **Problem:** Docker connects a container two networks in no set order, so the check fails about one run in four on the reference (D15).
- **Recommendation:** Compare the connect events as a set.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-136 · P4 · save index.json lacks containerd distribution.source annotations

- **Area:** engine · images
- **Where:** docker save OCI index.json
- **Problem:** Docker writes containerd.io/distribution.source.* annotations into the saved index.json; ctrs omits them (D16).
- **Recommendation:** Record the pull source per image and write the annotations.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-138 · P4 · tests/e2e.sh registry env breaks when PATH contains a space

- **Area:** tests · e2e
- **Where:** tests/e2e.sh R="env … PATH=$REG/cfg:$PATH $D"
- **Problem:** The unquoted expansion splits PATH on spaces (D17).
- **Recommendation:** Build the command as an array.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-139 · P4 · Start edge wording: host-network net.* sysctl and second-start missing network

- **Area:** engine · lifecycle
- **Where:** create validation, start network setup
- **Problem:** With --network host a net.* sysctl is refused at create; Docker creates it and fails the start in runc words, leaving created. On a second start of a container whose network is gone Docker says could not find a network matching network mode X (D17).
- **Recommendation:** Defer the sysctl refusal to start; match the second-start wording.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-140 · P4 · Build context upload ~16% slower through buildctl dial-stdio

- **Area:** perf · builder
- **Where:** daemon builder::dial
- **Problem:** CTRS-132 moved buildkitd off TCP; the engine now reaches it by exec of buildctl dial-stdio, and a fresh 256 MiB context upload takes a median 3.27 s against 2.81 s (3 runs, loaded host, indicative).
- **Recommendation:** A guest relay from vsock to the container unix socket would restore the speed; it needs a wire change, so do it with the next protocol bump.
- **Fix with:** make-it-fast
- **Effort:** M

### CTRS-141 · P4 · Failed start after DNS registration leaves the main network registration

- **Area:** engine · networks
- **Where:** start failure cleanup
- **Problem:** A start that fails after the main network DNS entry was registered leaves it registered (pre-existing; found by D17).
- **Recommendation:** Unregister on every start failure path; add a check that a failed start leaves no name resolving.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-142 · P4 · Template len, printf verbs, %T and eq differ from Go on Docker typed values

- **Area:** client · templates
- **Where:** docker_client/template.rs
- **Problem:** len of a MAC address, %d of a month, %T and eq on Docker typed values still differ from Go text/template (C9).
- **Recommendation:** Port Go fmt verb handling and len/eq for the generated types.
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-143 · P4 · version/info built lists name []interface {} in template errors

- **Area:** client · templates
- **Where:** docker_client version and info commands
- **Problem:** .Server.Components, .ServerErrors and .ClientInfo.Plugins are built by the client as untyped lists, so errors name []interface {} where Docker names the real slice type (C9).
- **Recommendation:** Build those lists as the generated moby types.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-144 · P4 · Client config gaps: empty alias target accepted, detachKeys ignored

- **Area:** client · config
- **Where:** docker_client configfile, attach/start
- **Problem:** An alias target of empty string is accepted where Docker refuses it; attach and start ignore detachKeys from config.json (C9).
- **Recommendation:** Refuse empty alias targets; read detachKeys as Docker does.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-145 · P4 · login without a reachable daemon does not fall back to client-side registry login

- **Area:** client · login
- **Where:** docker_client login
- **Problem:** With no daemon reachable, Docker logs in to the registry from the client; ctrs client reports a connection failure (C9). Now feasible with the owner-approved client HTTPS transport (CTRS-96).
- **Recommendation:** Use the ctrs-image HTTPS client for the fallback login as Docker does.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-146 · P4 · run.py --plugins should refuse to start without the ctrs-client link

- **Area:** tests · client
- **Where:** tests/client/run.py
- **Problem:** Without the ctrs-client link beside the client binary, plugin cases fail one by one instead of the harness refusing to start (C9).
- **Recommendation:** Check for the link at startup and exit with a named error.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-150 · P4 · Client TLS failures use rustls wording, not Go

- **Area:** client · registry
- **Where:** ctrs-image http_client errors
- **Problem:** Name mismatch, expired certificate and other TLS failures print rustls text where Docker prints Go crypto/tls and x509 wording (C10).
- **Recommendation:** Map rustls errors to Go x509 messages for the common failures.
- **Fix with:** reference-parity
- **Effort:** S

### CTRS-151 · P4 · stats all streaming table case flaky under a busy ctrs engine

- **Area:** tests · client
- **Where:** tests/client/run.py stats group
- **Problem:** Failed once in the integrated cell while the engine also hosted the devbox and registries; three reruns agreed (C10).
- **Recommendation:** Root-cause the timing dependency before deciding between a harness fix and an engine fix.
- **Fix with:** root-cause
- **Effort:** S

