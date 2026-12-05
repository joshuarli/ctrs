# Roadmap

This is the single plan for this repository: all current and future work, and the handoff for resuming it. Campaigns are sections below, and their items interleave in **Sequence**. "Resume the roadmap" means continue from **Status**.

## Status

- 2026-11-29 coordination: the ship sequence is CTRS-187 (engine stall), green Linux CI (red since 2026-11-28), one full proof run on main, the first `release.yml` release, then CTRS-147 (`~/usr` wiring). The coordinator on the `sentry` Mac integrates ctrs lanes into `main`; other sessions building ctrs (for example on `m1-max`) should build from `origin/main`, push only rebased fast-forwards, and record what they change here. Cross-host Intercom is not set up (no tailnet hub; see `~/usr/docs/intercom-tailnet.md`).
- 2026-11-30 lane D29 (CTRS-199, 204, 205, 206, 208, 209): the agent's accept paths start their host dials without waiting (a pending dial is polled for `POLLOUT` and finished in `step`, with the two seconds `dial` used to wait as its deadline), a streamed upload the engine refuses early prints the engine's answer instead of `broken pipe`, the two load-flaky engine tests are isolated at their cause (a forked child's inherited `flock`, a freed ephemeral port) and pass 50 of 50 whole-daemon runs under load, `CTRS_TEST_NO_NAT_LEGS` gives a documented way to run e2e over the published-port vsock fallback (e2e 561/561 in the default mode and 562/562 with it set, whose run put 158 published and 5 `host.docker.internal` connections on vsock and none on a NAT path), and the compatibility harness no longer depends on section order for `mirror-blob` or skips the xz and zstd import checks (compat-semantics 978/978 with none skipped). `cargo test --workspace` 558/558; clippy clean on macOS and aarch64 musl.
- 2026-11-28 owner direction: Docker replacement compatibility is the primary milestone, ahead of performance work; Kubernetes stays excluded. OrbStack remains the fallback until the milestone passes. Its campaign is [Docker replacement compatibility](#campaign-docker-replacement-compatibility). D1 to D24 are integrated: [docs/compatibility.md](compatibility.md) reads 134 verified, 0 wrong, 9 refused and 0 unqualified of 143 rows (from 74 verified and 25 wrong at `8354088`), with `tests/compat-semantics.sh`, `tests/compat-buildx.sh`, `tests/compose.py` and `tests/ecosystem/` as its evidence. These are first-status row counts, not full parity: verified rows still disclose mismatches and partial refusals. D3 must give those exceptions their own cases and dispositions. D5 fixed CTRS-38 (host relay behind the macOS firewall) and CTRS-33 (local multi-platform index and attestations) and found CTRS-40 (the build mirror serves a local single-platform pull for every platform) and CTRS-41 (buildx cancel hangs). D6 fixed CTRS-40 (pulls keep the registry index as their root) and traced CTRS-41 to the docker CLI's plugin socket under a long macOS TMPDIR, now refused by the harness. D7 fixed CTRS-37 (UDP and hairpin at the gateway) and CTRS-43 (unqualified names run the host platform); CTRS-42 did not reproduce. D8 kept dangling images (CTRS-50) and pulled every tag (CTRS-51); CTRS-49 was already fixed. D9 gave the eight unqualified rows effect tests against the reference and fixed what differed (volume options, ulimits, groups, `--init`, log bounds, import, classic RUN failures, prune `until`); compressed import beyond gzip stays refused (CTRS-57). D10 fixed the owner-ranked losses: blocking remote log sinks apply back-pressure to their own container only (CTRS-34), blobs no record or in-flight lease holds are collected (CTRS-54), and the guest kernel enables iocost and IO throttling (CTRS-35, `Image` sha256 `97fbf7ce…`). Kernel effects still lack a native Linux Docker reference (CTRS-81). Open: CTRS-36, 39, 44 to 48, 52, 53, 55 to 62 and 69 to 81, then the replacement trial. The guest kernel options for the crabc consumer (CTRS-17 to 19, PROC_CHILDREN and the distribution syscall set) landed; CTRS-20 is a guest scheduler defect.
- 2026-11-28 owner direction: add a native Docker-compatible `ctrs client`, with Docker as the external behavior oracle until replacement is qualified. [Native Docker-compatible client](#campaign-native-docker-compatible-client) C1 and C2 start immediately, in parallel with engine compatibility; neither waits for Linux evidence preservation or the performance campaign. This is an accepted plan, not an implemented command. Existing top-level Docker routes still delegate during qualification. C1 landed (`53d1629`): `version`, `info`, `ps`, `images`, `inspect`, endpoint precedence, API negotiation and the Go-template engine, with the four-cell runner `tests/client/run.py` (client cell 80/80; integrated 53/80, all 27 misses engine gaps CTRS-69 to 75; client gaps CTRS-76, 77). C2 landed (`d5c8bd3`): real Compose v5.5.0 and buildx v0.39.0 are hosted as Docker CLI 29.10 hosts them, through the `ctrs-client` reentry entrypoint, and first builds and `compose up --build --wait` pass in all four cells with no Docker executable; follow-ups CTRS-64 to 68. C3 landed (`dd6fe0f`): run/create/start/stop/kill/wait/rm/exec/attach/logs/events/stats/cp with Docker's stream, terminal and exit behavior (client cell 208/211; the three are a refusal, a Docker defect and a flaky oracle case). C4 landed (`d071180`): images, archives, networks, volumes, system, login/logout and context commands (client cell 278/278; `manifest` and context mutation refused, CTRS-96). C1 to C4 rows are in [docs/client-compatibility.md](client-compatibility.md). D11 fixed the engine gaps C1 found (CTRS-69 to 73): the integrated cell rose from 53/80 to 63/80. D12 fixed json-file rotation that lost all but the newest 21 MB of a 268 MB log (CTRS-86), `stop -s` (CTRS-82), runc exec error wording (CTRS-83) and inspect's declared fields (CTRS-84, 59). C6 landed (`e3bef9c`): one owner for references, platforms, units, base64, pull progress, signals and terminal checks; run/create pulls use the selected credentials (CTRS-95); `cargo xtask host` makes the `ctrs-client` link (CTRS-66; other install paths CTRS-108). Client cell 485/489 across all 489 four-cell cases. C7 landed (`5b6b5f4`): context create/export/import/rm/update, container prune, search, `--gpus` and device throttles, compressed `cp`, Docker's terminal colors, harness scratch under `.work/`, and the `ctrs-client` link in `xtask linux`; client cell 509/512. `ctrs client` still ignores `currentContext` for endpoint selection pending the owner's decision (CTRS-118); `manifest` (CTRS-96) waits on the client HTTPS dependency decision. C5a landed (`d6af613`): a documented Docker-free install and `tests/client/clean_install.py`, which installs into an empty prefix with no reachable Docker executable or socket (sandbox-exec on macOS, strace-audited on Linux) and drives pull/run/exec/cp/build/buildx/compose/login/push/save/network/volume and interruption through `ctrs client`: macOS 22/22, Linux 21/22 (CTRS-122). Remaining C5: the owner-project trial and alias migration. D13 fixed attached `run --rm` log truncation (CTRS-103), commit of created containers and of declared fields (CTRS-60, 104), restart exit codes (CTRS-105), exec failure semantics (CTRS-106) and Docker's event set and order (CTRS-87). D14 refused cluster-volume options and fixed volume records (CTRS-91), added Docker's init layer so a fresh container diffs empty (CTRS-100, 36), kept hard links and times in cp (CTRS-85), sent the console size before the program runs (CTRS-88), entered working directories as root first (CTRS-111) and reported restart backoff as `restarting` (CTRS-112); it also stopped `volume rm -f` deleting an in-use volume and `rm`/prune removing a restarting container. D15 (wire protocol 11) kept archive owners in `cp` and chowned `cp -a` to the container user (CTRS-116), matched pull/push/history/save/import (CTRS-92), applied `enable_icc` and kept connect options (CTRS-90), and added volume mount events (CTRS-113). C8 landed (`f27757e`): templates and `json` run over the moby Go types Docker 29.10 uses (CTRS-76), `cp` decodes bzip2/zstd and reports gzip corruption with Go's wording (CTRS-119), Docker's debug lines and `config.json` type warnings (CTRS-77), and a pointer to ctrs's plugin install steps when buildx or Compose is missing (CTRS-123); client cell 523/526. C9 landed (`266cefe`): templates call Docker types' methods and name Go's types in errors (CTRS-131), `config.json` keys match as Go's `encoding/json` does (CTRS-130), too-long socket paths fail in Docker's words (CTRS-129), `--version` carries the source revision (CTRS-128) and the `info` Runtimes line compares as a set (CTRS-98); client cell 533/534, the one a Docker defect. The owner decided on 2026-11-29 that the client follows `currentContext` (CTRS-118) and reuses ctrs's HTTPS client for `manifest` (CTRS-96); C10 implemented both (`6fa91d4`): endpoint selection follows `currentContext` in Docker's order, and `manifest` inspect/create/annotate/push/rm runs over `ctrs_image::http_client` with no new crate; Docker Hub web login stays refused (device-code login needs a browser); client cell 595/596, the one a Docker defect. Lane C5b ran the owner-project trial on kache and bctl (`2c7ea15`, `tests/client/trial/`): kache's builder image, `run --init` and in-image build matched Docker except one known inspect field (CTRS-75); bctl's image builds fail identically on both engines from bctl defects (BCTL-171), so its run, save and load paths wait on that fix, and kache's `make build` fails on both from a kache defect (KACH ticket). No client gap was found. C12 (`e429e58`) added Go's proxy selection and `/etc/docker/certs.d` to client registry requests (CTRS-149, 148), listed plugins (CTRS-64, 143), plugin hooks (CTRS-65), alias and detachKeys rules (CTRS-144), typed template functions (CTRS-142) and Go's x509 wording where webpki verifies (CTRS-150, partly); client cell 603/604, the one a Docker defect. C13 (`dfce9ec`) reached tcp:// engines with Docker's TLS options and ssh:// engines through `system dial-stdio`, and context create/update/import now write those endpoints (CTRS-67); hook flag defaults and the remaining printf verbs (CTRS-173); client cell 601/604. It found an engine wedge under large streams over a mounted engine socket (CTRS-187, P2). C11 (`lane/c11-linux-trial`) ran the kache trial on a Linux engine (same as Docker except CTRS-75) and an engine stop/start/downtime trial on macOS and Linux through the client: all matched Docker except `on-failure` containers not restarting at engine start (CTRS-158, P2; D19 fixed it with the events shutdown sequence, CTRS-159) and the events stream at shutdown (CTRS-159); `login` falls back to a client-side registry login with no engine (CTRS-145). After C5 and C10, ctrs is promoted to the owner's Docker engine and client on macOS and Linux: a `docker` shim in `~/usr` that re-execs `ctrs client`, owned-tool help and agent instructions stating that `docker` is ctrs (CTRS-147). D16 made a default-builder `--push` to a loopback registry work on both drivers and the Linux engine (CTRS-121, 122), applied endpoint `ifname`/`sysctls` (CTRS-124) and the bridge options (CTRS-39, three refused), fetched the attestation manifest on pull (CTRS-44) and fixed `SizeRootFs`, start 304 and kill restart edges (CTRS-117). It found that default-bridge containers can reach the managed builder's buildkitd API (CTRS-132, P2). D17 closed that: buildkitd listens on its unix socket only and the engine reaches it through `buildctl dial-stdio` (CTRS-132); failed starts keep Docker's state and wording and extra networks connect before the program (CTRS-134, 133); eth0 sysctls migrate and `host_ipv4`/`host_ipv6` are refused (CTRS-135); build-cache prune takes moby's filters (CTRS-93). D18 made the aarch64 musl target lint clean (CTRS-137), cleaned DNS names after failed starts (CTRS-141), and matched Docker's start errors, FinishedAt, commit history, Env order, stopped-container stats, prune sizes and log option checks with gzip rotation (CTRS-139, 62, 114, 120, 107); a never-started container still prunes 0 bytes where Docker frees 4,096, accepted. D19 restarted `on-failure` containers at engine start and ended event streams cleanly at shutdown (CTRS-158, 159), decoded request paths and refused bad image names with 400 (CTRS-101), named containers in errors as Docker does (CTRS-89), and closed CTRS-94, 125, 126 and 152 to 156; e2e 560/560 with Compose, compat-semantics 763/764. D20 unpacked layers at pull (CTRS-99), imported bzip2/xz/zstd (CTRS-57), bounded and leased the build mirror (CTRS-163, 80) and closed CTRS-45 to 47, 52, 53, 55, 56 and 136; compat-semantics 780/781. D21 ran `top` `ps_args` through a guest procps-compatible `ps` (CTRS-161), reported Swarm `inactive` (CTRS-127), treated a zombie daemon as stopped (CTRS-160), honoured `CTRS_STATE_DIR` everywhere (CTRS-23), matched fluentd's options and backoff (CTRS-78, 79), cp member names and build tag wording (CTRS-164), and fixed harness port and shell dependencies (CTRS-48, 115, 138); compat-semantics 811/812. D22 overlapped unpack with downloads and sent Docker's per-layer progress (CTRS-166; postgres pull 11–18% faster, still about 1 s), decoded bzip2/xz/zstd `cp` uploads (CTRS-168), stored and unpacked imports as Docker does (CTRS-169) and kept each root's save annotations (CTRS-165). D24 read layers straight from the share with hardware CRC and chunk reuse (CTRS-183; postgres pull about 25% faster), gzipped commits and stored commits and imports under Docker's manifest (CTRS-184), fetched referrers and matched build media types (CTRS-185), and worded cut bzip2 (CTRS-186); compat-semantics 854/855. D23 raised the served API to 1.54 with each version's changes from 1.40 (CTRS-74, 180), refused five 1.48–1.53 features honestly (CTRS-193 to 197), moved exec-user and workdir refusals to Docker's points (CTRS-179), and closed CTRS-167, 170, 171 and 172; e2e now runs with the owner's PATH. Open engine and client follow-ups are in TODO.md.
- 2026-11-30 N-1 closed: the native Linux engine is runtime-qualified (lane L1). A x86-64 Alpine host (kernel 7.2.9, 32 cores) ran a ctrs built from the lane as root under `examples/openrc/ctrs` with its socket owned by group `ctrs`, and from a second shell against that socket `tests/e2e.sh` passed 529/0 with 31 skips, `tests/compat-semantics.sh` 965/0 with 9 skips, `tests/linux-host.sh` 28/28, `cargo test --workspace` 677/0 natively (as root, which the Linux tests need), and a 36-check production-flag smoke of lisa's run shapes (host networking with a port below 1024, read-only roots, `no-new-privileges`, dropped capabilities, env files, file and directory bind mounts, tmpfs ownership, published ports, `--stop-timeout`, `restart unless-stopped` across an OpenRC restart, `docker save`/`load`) passed with no failures. Seven defects found on the host were fixed in the lane with regression tests, five host or service gaps are filed as CTRS-211 to 215, and `docs/install.md` no longer calls the Linux path a preview. Details: the 2026-11-30 entry in [decisions.md](decisions.md).
- 2026-12-04 CTRS-230: kernel patch 0020 keeps a bind-mounted file's inode, and so its `st_ino`, across root lookups. 0018 left root-named entries stale, virtiofs deleted them at their last `dput`, and Apple's server renumbers a file the guest forgot, so GNU `cp` and Python's `rmtree` refused bind-mounted files in root containers. The `bind-identity` e2e cases fail on the 0001–0018 kernel and pass with 0020. The guest kernel ships with the next release; see the 2026-12-04 entry in [decisions.md](decisions.md).
- 2026-12-05 FND2 (#30): engine import, archive upload and `ctrs client cp` decode bzip2, xz and zstd in process through XSH's `xsh-codec` 0.1.0 (tag `xsh-codec-v0.1.0`), so neither the engine host nor the client needs or runs a codec program. The owner accepted the one changed malformed-upload effect (a damaged xz archive no longer leaves an empty directory) and the busy-host client CPU ratios (bzip2 1.37x, xz 1.28x) without further measurement. Evidence: [evidence/xsh-archive-dist-2026-12-03.md](evidence/xsh-archive-dist-2026-12-03.md).
- Native performance paused 2026-11-28 after the W12/W13 diagnosis, before Linux evidence preservation. Resume prompt: "resume the roadmap". L1 is the first performance task when its Linux host is available, not a prerequisite for D or C work.
- Historical performance baseline: last accepted source revision `c395d39`; Mac integration was green at `b5ec34b` (smoke 21/21, e2e 509/0/0, watch recovery, inode bound and layer expansion). New compatibility evidence at `785ca09` records e2e 556/0, Compose 134/0, Dev Containers 12/0 and buildx 168/168 default plus 128/128 container. Those results do not refresh the performance baseline or close its gates.
- All macOS performance gates remain open. W1 warm, W6, W7 and W8 were remeasured at `b5ec34b`; other cells retain their recorded binary identities.
- `.work/` was deleted on 2026-11-28 (132 GiB). Unique scratch scripts and reports are on `archive/ctrs-scratch`; conclusions are in tracked docs. Rebuild order before the first gate:
  1. `mkdir -p .work/tmp .work/native-perf/inputs && export TMPDIR="$PWD/.work/tmp"`
  2. `python3 bench/native/fixtures/w12/prepare.py`
  3. `python3 bench/native/fixtures/w8-v6/prepare.py`
  4. Export/save the pinned worker from OrbStack as in `bench/native/fixtures/w11-v2/README.md` lines 11-17, then `python3 bench/native/fixtures/w11-v2/restore.py .work/tmp/w11-worker.tar`
  5. `python3 bench/native/fixtures/w7/httpie/prepare_wheels.py`
  6. `make test-bench`
- Recoverable: rejected full-sync candidate `8a233fe` (Fsync to Full) — `git show archive/ctrs-scratch:patches/mac-w3v4-full-sync.patch | git apply`. Restore any archived scratch file with `git show archive/ctrs-scratch:<path> > <path>`.
- Parked branches: `campaign/build-mirror-vsock-b5ec34b` (no strict W6/W7 win; retry with a new causal hypothesis), `diagnostic/vsock-rtt` (diagnostic only, not for main), W12 full-bind (needs a transport design), W11 `campaign/w11-bind-completed-cycles`, `campaign/w11-required-cells-20261117` and `campaign/w11-admission-20261117` (unaccepted; review, native proof, durability admission and bounded growth), `campaign/np-full-sync` (durability decision and fresh resources), refusal TTL candidates (re-establish the baseline first).
- Next: continue D1 to D3 on the remaining engine cases and start C1 plus C2 with separate owners. Copy and verify Linux evidence (L1) when available, before qualifying the integrated Linux runtime (L2). Do not repeat finished Linux performance investigations.

## Sequence

Take independent ready items in parallel. D and C work do not wait for the
paused performance lane. C acceptance below describes work to implement;
the new client module, contract table and harness do not exist yet.

| ID | Campaign | Owned files or resources | Prerequisites | Acceptance command |
| --- | --- | --- | --- | --- |
| D1–D3 | Docker replacement compatibility | Existing engine lane ownership below, `docs/compatibility.md`, matching effect tests | Current runtime; owned reference and ctrs engines for execution | Existing semantics, buildx, Compose and ecosystem suites; give mixed-row exceptions separate statuses and qualify independent host/kernel behavior. |
| C1 | Native client: first useful slice and oracle | New `crates/ctrs/src/docker_client/` core; `crates/ctrs/tests/client_offline.rs`, `tests/client/`, `docs/client-compatibility.md` | Start now; offline tests need no engine | Add and pass `cargo test -p ctrs --test client_offline`; run the core slice through the four cells below when engines are available. |
| C2 | Native client: plugin host and first-build proof | New `docker_client/plugins.rs`, `tests/client/` plugin cases; narrow builder-provisioning changes | Start now alongside C1; agree endpoint/dispatch interfaces, then use real pinned plugins and an owned engine | Real `ctrs client build`, `buildx build`, `compose build` and `compose up --build --wait` with Docker absent, plus reentry, cancellation and image-use assertions. |
| C3 | Native client: lifecycle, terminals and streams | `docker_client/commands/`, `docker_client/streams.rs`, client effect and PTY fixtures | C1 transport/dispatch; independent of C2 | Four-cell run/exec/attach/logs/wait/copy cases; exact process exits and stream integrity, terminal restoration, bounded memory. |
| C4 | Native client: command and configuration coverage | Client command/render/config/auth modules and client contract cases | C1; integrate C3 streams where needed; independent of C2 | Close per-command/per-option gaps for images, networks, volumes, system, formatting and credentials against the pinned oracle. |
| C5 | Native client: installation and migration | Install/package docs and scripts, client results; one integrator for existing aliases | C1–C4 qualified for the replacement contract; engine gaps remain visible | Fresh macOS and Linux installations, Docker absent, actual-project trial and separately recorded engine/client results; migrate only qualified aliases. |
| L1 | Native performance | `/home/ubuntu/ctrs-evidence/`, durable destination | Linux host and off-host storage | Copy all evidence; run `sha256sum -c` for every committed `docs/evidence/linux-*.sha256` from its documented root. |
| L2 | Native performance | Linux runtime, `crates/ctrs-init/`, `tests/` | L1; owned Linux engine and isolated Docker | `CARGO_ENCODED_RUSTFLAGS="" cargo xtask linux --arch amd64`, `make test`, `make lint`, root `cargo test -p ctrs-init --target x86_64-unknown-linux-musl`, `tests/linux-host.sh`, `tests/kernel-features.sh`, and `tests/e2e.sh` on each owned engine. |
| L3 | Native performance | Linux layer store | L2; running ctrs | `CTRS_SOCKET=<sock> CTRS_LAYER_ROOT=/var/lib/ctrs/layers tests/layer-expansion.sh`, including zstd-refusal-cleanup. |
| W11 | Native performance | `bench/native/`, owned Mac engines | frozen cell contract, durability admission, bounded growth and review | Run one 12-hour mixed leg per engine with the finite supervisor; verify outputs, errors and growth. |

## Campaign: Docker replacement compatibility

### Goal

A stock Docker CLI, buildx and Compose perform the relevant Linux-container workflows with the same observable behavior as the reference engine. A request ctrs cannot honor fails clearly; that refusal is still a missing feature until it is implemented and qualified. Returning success, a routed endpoint or a passing performance workload is not evidence of compatibility.

Reference: Docker Engine 29 with its default containerd image store, run as the dockerd inside a ctrs devbox (`examples/devbox/`) on the same guest kernel, or OrbStack's engine for Mac-boundary behavior. Record the CLI, Compose, buildx, BuildKit, reference engine and ctrs identities with every result.

The devbox reference isolates engine behavior but shares ctrs's guest kernel
and Mac file transport. Matching failures there do not qualify a feature
that works on ordinary Docker hosts (for example CTRS-35's missing blkio
controllers). Add an independent native Linux Docker reference for kernel
effects and OrbStack on the Mac for bind files, notifications, networking,
sleep/wake and recovery. Keep unavailable cells unqualified.

Source: an owner-supplied review of `4e1de56` (resource, namespace, SecurityOpt, logging and mount options accepted without effect; buildx default-driver `moby` exporter forwarded to standalone BuildKit for untagged and push builds; local multi-platform index and attestations flattened; Compose and client ecosystem coverage narrower than full parity).

### Lanes

| ID | Scope | Owned files | Acceptance |
| --- | --- | --- | --- |
| D1 | Silent semantic mismatches: CpusetCpus/Mems, memory reservation and swap, other resource fields, `docker update`, PID/IPC/UTS/network namespace modes, custom seccomp and other SecurityOpt, logging drivers, bind propagation and volume subpaths | `crates/ctrs/src/daemon/api.rs`, `engine.rs` (container create/update, not VM boot), `logfile.rs`, `crates/ctrs-init/`, matching tests | Each field either takes effect, verified by its observable effect against the reference, or fails with a clear error; no field that changes behavior is silently accepted. |
| D2 | buildx: default Docker driver and docker-container builder qualified separately; untagged, tagged, `--load`, `--push`, annotations, multiple outputs, OCI export; secrets, SSH, auth, named contexts, cache import/export, Bake, cancellation, builder restart; local multi-platform index, provenance and SBOM | `crates/ctrs/src/daemon/buildgrpc.rs`, `builder.rs`, `mirror.rs`, `crates/ctrs-image/`, `tests/build*` | Each case's image contents, tags, architecture, metadata and registry artifacts match the reference or fail clearly; the `moby` exporter path is reproduced and fixed. |
| D3 | Contract and ecosystem: the field- and operation-level compatibility table, Compose matrix (`up --build --wait`, health, jobs, recreate, scale, profiles, exit propagation, file secrets/configs, `develop.watch`, external resources, interruption), Testcontainers and Dev Containers workloads, strudel's host-boundary contracts not already covered | `docs/compatibility.md`, `tests/compose*`, `tests/ecosystem/`, `README.md` compatibility wording | The table states verified, implemented-but-unqualified, unsupported and wrong-behavior for every row, each verified row pointing at a test that checks the effect. |

D3 must split mixed rows into independently asserted cases; a passing base
case does not qualify the exception in its Notes column. Preserve known
losses such as blocking remote logs dropping lines, unapplied top/events
options, image filtering/removal differences and unreclaimed rebuild blobs.
Prioritize log loss, unbounded blob retention and host/kernel gaps before
cosmetic output differences.
Keep the stock Docker-client suites as a permanent engine compatibility
gate as the native client arrives.

Replacement trial after D1 to D3: a frozen candidate runs the owner's projects through normal use, restart, sleep/wake, interrupted operations, persistence, export/restore and cleanup, then the long reliability leg. The engine trial can proceed before the native client is complete; C5 repeats the applicable workflows through `ctrs client` before claiming a replacement that needs no Docker CLI. Full-bind performance losses stay recorded separately.

## Campaign: Native Docker-compatible client

### Goal and boundaries

Ship `ctrs client [GLOBAL OPTIONS] COMMAND ...` as a native Docker-compatible
client, so installed ctrs workflows no longer require a separately installed
Docker CLI. Docker remains a pinned development/test oracle. Keep upstream
Compose and buildx as supported plugin binaries; do not rewrite Compose,
Bake, BuildKit or Dockerfile semantics to remove the Docker executable.
The supported installation must supply the required plugins or install them
through a documented ctrs path, without sending the user back to Docker.

The client speaks public Docker Engine and, where the command requires
them, registry/plugin protocols. It must work against both ctrs and the
reference engine. Do not call engine internals or the guest protocol, share
server request construction to make tests agree, or fall back to `docker`.
Client failures and engine failures are separate work items.

Keep the engine's local Unix-socket control plane. Qualify client Unix
endpoints on macOS and Linux first; other client transports remain explicit
gaps, not implicit parity. Specify endpoint/config precedence before the
first slice: the intentional default is the ctrs socket when no endpoint
is selected; explicit host/local-context selectors and Docker environment
variables must have documented, oracle-tested precedence and conflicts.
Do not silently create/edit Docker contexts, change the user's selected
builder, or redirect a command to another engine. Use isolated config and
data roots in tests. Explicit login/logout can update credentials in the
selected credential store without losing unrelated configuration.

The new namespace is opt-in while it is incomplete. Existing `ctrs run`,
`ps`, `build`, `compose`, etc. retain their current delegation until their
native equivalents qualify and a small migration change switches them.
Native commands never silently delegate unfinished options. The installed
client contract must list every relevant pinned Docker command family and
option, including gaps and intentional differences. Kubernetes remains
excluded; an existing engine refusal or an unimplemented client command
must not disappear from the replacement score by being called out of scope.

### Start now; keep ownership narrow

C1 lands the first usable slice, with its contract and tests in the same
change: `ctrs client --help`, `version`, `info`, `ps`, `images` and `inspect`,
Unix endpoint resolution, API negotiation, supported flags, output and
error/exit behavior. Create `docs/client-compatibility.md` as a results
table, not a second plan. Add a small four-cell runner under `tests/client/`
and an offline fake Unix HTTP server. Exercise fragmented/chunked responses,
malformed or truncated bodies, API errors, missing sockets, flag boundaries
and offline help. Mark partial command/format support explicitly. Do not
wait for a comprehensive harness before landing working commands.

C2 starts alongside C1: prove real Compose/buildx interoperability and a
first build with no Docker executable before expanding the command list.
A stub plugin or `buildx version` alone is insufficient. Use the endpoint
and dispatch contract from C1 without waiting for its whole command slice.

Use a new `crates/ctrs/src/docker_client/` module for transport, parsing,
rendering, configuration, streams, commands and plugin hosting. The current
`client.rs` is a management helper that buffers responses and sets a
120-second read timeout; it is not a general streaming Docker transport.
Keep it and `docker.rs` stable initially. One integrator owns `main.rs`,
`help.rs`, `cli_names.rs` and Cargo dependency changes; C2 owns plugin code,
minimal native `system dial-stdio`/reentry behavior and narrowly assigned
provisioning changes, without waiting for C4's system-command coverage.
D lanes retain daemon/API,
image-store and guest ownership. Avoid a shared-engine/client refactor.

Route the client before the ctrs-only `engine_version_check()` and give it
an explicit process-exit path: a reference Docker server's version is not
the ctrs package version, and container/plugin exits cannot all become 1.
Preserve command arguments and paths, including `run IMAGE --help` and
arguments after `--`; management help must not consume container arguments.

### Docker as the oracle

Keep four independently reported cells for each applicable fixture:

| Client | Reference Docker engine / independent OrbStack endpoint | ctrs engine |
| --- | --- | --- |
| Pinned stock Docker CLI | Reference behavior | Engine compatibility |
| `ctrs client` | Client compatibility | Integrated replacement |

Start with the recorded Docker CLI 29.10.0, Compose v5.5.0 and buildx
v0.39.0 identities; also pin executable hashes, Engine/BuildKit versions,
API negotiation/overrides, guest assets and fixtures. Version changes start
a new result set. Record the actual endpoint and running binaries. Use
owned resources with equivalent initial state for each mutating cell;
never run destructive comparisons on the user's projects or shared engine
state. Existing engine tests remain useful and must not be rewritten to
depend only on the new client.

Compare exit codes, stdout/stderr, request meaning and observable effects:
resources, files, image contents, platforms, credentials and persisted
state. Normalize only declared unstable values such as generated IDs and
timestamps. Do not erase missing fields, stream loss, errors, different
defaults or platform selection. Keep fixtures/expectations independent of
the native implementation. Record an oracle defect explicitly rather than
copying it or changing expected results to make the candidate pass.

If the new client fails against Docker, investigate the client. If stock
Docker fails against ctrs, investigate the engine. If only the combined
cell fails, investigate integration/negotiation. Both clients agreeing on
the same wrong ctrs result is not parity. The 130-row engine table is not
the native-client score; unrun or partial cases remain unqualified.

### Required behavior, delivered in useful increments

| Slice | Observable contract |
| --- | --- |
| Parsing and output (C1, C4) | Docker command/alias grammar, flag position/repetition, `--`, defaults, filters, quiet/JSON output, truncation, help/errors and `--format`. A few template substitutions do not qualify Go-template compatibility; track expression-level gaps. |
| Containers and streams (C3) | Create/run/start/stop/restart/kill/wait/rm, exec/attach, logs/events/stats and copy; stdout/stderr multiplexing versus TTY bytes, stdin half-close/EOF, signal forwarding, resize/detach, terminal restoration and cancellation. Preserve Docker's 125/126/127 cases and container/plugin exits. Idle streams must not inherit a fixed request deadline. |
| Images and archives (C4) | Pull/push/tag/list/inspect/history/remove, save/load/import/export/commit and relevant manifest operations, platform/index/attestation handling and registry errors. Verify resulting content; stream large archives with bounded memory and correct file metadata. |
| Networks, volumes and system (C4) | Create/inspect/list/connect/disconnect/remove and supported prune/df/top/update operations, including filters and refusal behavior. Preserve existing safety prompts, force flags, resource selection and error status. |
| Config and auth (C1, C4) | `--config`, `DOCKER_CONFIG`, host/context and API-version selection, registry auth, `credsStore`/`credHelpers`, login/logout and relevant auth environment variables. Native pull/push and plugins use the same selected credentials; helpers are allowed dependencies, tokens never appear in logs. |
| Build and Compose (C2) | Upstream plugin host contract, first-use provisioning, `build`/`image build`/`builder`/`bake` forwarding, both default and docker-container drivers, loaded runnable images, push/export, secrets/SSH/auth, caches, named contexts, multi-platform metadata, cancellation and Compose lifecycle/build/watch. |

Add correctness fixtures with each useful slice, then use the existing
effect suites where applicable. Measure client startup/command latency,
CPU and peak memory separately; bound bulk-transfer memory. A faster
client does not refresh engine/VM performance evidence, and a second full
performance campaign is not a prerequisite for implementing it.

### Early plugin and installation gates

The first C2 integration must exercise the actual pinned plugins:

1. **Discovery and invocation.** Implement Docker-compatible plugin
   discovery, metadata validation, global-option forwarding, config/env,
   stdin/stdout/stderr, working directory, process exits and signals.
   Test invalid metadata and precedence/shadowing as well as successful
   discovery. Compose must find the same buildx through its own discovery
   and run its nested Bake path. A ctrs-private plugin directory visible
   only to the host is insufficient.
2. **Executable reentry.**
   `DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND` is one executable path, not the
   string `ctrs client`. Provide a ctrs-owned executable entrypoint (or
   tested argv[0] entrypoint) that independently enters native client mode.
   Prove `system dial-stdio` reentry with global flags, and reentry from
   another terminal without relying solely on an inherited environment
   marker. It must never reach the legacy Docker-delegation dispatcher.
   No global `docker` alias is installed as a side effect.
3. **First build and normal selection.** `builds.rs::builder()` currently
   shells out to `docker buildx version/inspect/rm/create`; remove that
   dependency from the native path. Prove a first `ctrs client build`,
   `buildx build` and `compose up --build --wait` with fresh state, including
   managed-builder creation where used. Preserve plain-build default
   builder/local-load behavior and explicit builder selection; inspect
   and run the result rather than accepting a successful solve alone.
   Until C3's native `run` exists, the independent fixture harness can
   inspect/run that result through the public Engine API or the separate
   oracle process. Those checks stay outside the Docker-free candidate
   execution environment; C3 then adds the native-run assertion.
4. **Interruption.** Exercise plugin cancellation, parent termination,
   pipe/terminal input and exit propagation, including long macOS `TMPDIR`
   paths. Docker's known cancellation-socket failure is a regression case
   to handle, not a required behavior to reproduce.
5. **No Docker executable.** A fail-on-invocation Docker sentinel helps
   during development. C5 additionally runs on fresh macOS/Linux installs
   where Docker is genuinely absent, using packaged plugins and declared
   credential helpers. Audit child executable provenance and bootstrap:
   removing Docker from PATH alone is insufficient because current
   discovery also searches beside ctrs. No sibling or hidden absolute
   Docker fallback is allowed. The oracle runs separately in the test
   harness, never inside the native candidate path.

Implementation references are pinned upstream source, not assumptions
about a generic subprocess launcher: Docker CLI
[plugin manager](https://github.com/docker/cli/blob/v29.10.0/cli-plugins/manager/manager.go),
[plugin reentry](https://github.com/docker/cli/blob/v29.10.0/cli-plugins/plugin/plugin.go),
[cancellation socket](https://github.com/docker/cli/blob/v29.10.0/cli-plugins/socket/socket.go)
and [build forwarding](https://github.com/docker/cli/blob/v29.10.0/cmd/docker/builder.go);
Compose [Bake](https://github.com/docker/compose/blob/v5.5.0/pkg/compose/build_bake.go)
and [shellout](https://github.com/docker/compose/blob/v5.5.0/pkg/compose/shellout.go);
buildx [terminal reentry](https://github.com/docker/buildx/blob/v0.39.0/dap/debug_shell.go).

### Replacement and cutover

C5 requires the versioned client contract, real Compose/buildx workflows,
installation without Docker, and the owner's representative projects on
macOS and Linux. Reuse the engine replacement trial's restart, sleep/wake
(Mac), interrupted operations, persistence, export/restore and cleanup
cases through the native client. Report remaining engine and client gaps
separately; refusal is truthful behavior, not delivered feature parity.
Keep stock-client regression coverage permanently, even after native
commands qualify. Change existing aliases only after their native cases
pass, with help/install docs and explicit failure for any remaining gap.
Ship useful qualified subsets early; do not advertise full replacement
before this gate, and do not wait for an OrbStack performance win to start
or deliver the client.

## Campaign: Native performance

### Goal and state

Make normal headless ctrs workflows on Apple Silicon macOS meet and exceed OrbStack on the same Mac using native linux/arm64 containers. Measure correct useful work, CPU, memory, storage, recovery and reliability without weakening durability. The native linux-amd64 lane compares ctrs with dockerd separately; Linux results never close macOS gates.

The owner accepted some background noise for W2 diagnostics. Use interleaved work and observer controls, disclose activity and preserve failures. Scored measurements retain their admission and correctness rules. No full gate has passed.

### Decisions

- Production defaults are gzip loads, Cached+Fsync disk and 250 ms refusal TTL. SCHED_MC, LSE, uprobes, registry vsock, relay batching, extra virtiofs devices and readiness logging are not promoted. H3 and cache-usage fixes remain. See [reconciliation](evidence/main-reconciliation-2026-11-23.md).
- Registry vsock was non-inferior in ten-pair W6/W7 comparisons without a strict win; do not promote it.
- W12 full-bind is a recorded VZ-bound loss: workflow 1.30×, install 2.11×, verification 4.16×. Mixed and volume layouts are near parity. A sync-to-volume screen estimated 0.93–0.96× OrbStack full-bind with a native Mac writer, but docker cp back took 52 seconds. No transport was built.
- Preserve Fsync. Promoting Full requires an explicit decision and fresh storage cohorts. W3 ENOSPC recovery does not establish equivalent power-loss durability.
- Do not repeat the finished Linux W2 candidate loop, three HTTPie residual attempts, W5 observer investigation or exhausted W13 headroom configurations.

### Baseline

The Mac runtime passed at `b5ec34b`; the [reconciliation record](evidence/main-reconciliation-2026-11-23.md) identifies its artifacts and results. W1 warm, W6, W7 and W8 timing and footprint cells were strict wins in ten-pair installed-default comparisons at that revision. Prior measurements remain descriptive and belong to their recorded binaries. Host NAT CPU attribution is incomplete. W2 offered-rate trials missed pacing; W2 guest-direct CPU and W12 full-bind remain losses. W13 is tool-limited under the twofold headroom guard.

The 2026-11-20 Linux 6.18.58 guest build proof used ARM64 Image SHA-256 `f953d09d34b0f3fe5ca2fd089727ce64ee6e9942ba2c52a896a769477d7c2225` and AMD64 bzImage SHA-256 `67032e023cb67185ff1746b2ed4ab8130c76d7723c56402b4ceacaf4a5933b4e`. Build timestamps affect these hashes; this is build proof, not runtime qualification.

The Linux host baseline is Ubuntu 22.04.5, kernel 6.8.0-1060-aws and Docker 29.9.2. H3 measured C/B 0.773 [0.707, 0.786] and C/D 1.164 [1.036, 1.180]; Linux resource accounting is not macOS physical footprint. See [Linux results](evidence/linux-amd64-checkpoint-2026-11-22.md) and [integrated runtime](evidence/linux-integrated-runtime-2026-11-22.md).

### Acceptance

Freeze inputs, workloads, resource budgets and statistical procedures before optimization. Coverage requires W1–W10 exact work and outputs on both engines. Parity requires every critical timing, tail, CPU, physical-memory and allocated-storage cell to have paired 95% upper confidence bound ≤1.03, plus correctness and recovery. Leadership requires the equal-family W1–W10 primary geometric mean upper bound ≤0.90, strict ≥5% improvements in default W6 and W7 and two of W1/W2/W5/W8, without hiding a losing critical cell. W11 requires 12 hours per engine with no unexplained deaths or errors, correct durable data and bounded growth. A fresh signed release, isolated roots and independent held-out workload must reproduce the result. Unknown cells are unqualified.

#### Workloads and metrics

Retain W IDs for traceability. Changed inputs, assertions, cache semantics
or metrics start a new fixture/baseline version; never pool history.
Current proxies remain pilots until upgraded.

| ID | Complete user task | Primary outcomes and integrity |
| --- | --- | --- |
| W1 | Compose up API + Postgres + Redis | Command-to-health and verified read/write; persisted data after restart; startup failures |
| W2 | API reads/writes at fixed offered load and saturation | Successful requests/s; end-user p50/p95/p99; exact accepted records; published-port and container-to-container paths |
| W3 | Migrate/seed database, transact, checkpoint, restart | Fixed successful transactions/s, p95, recovery, exact data and allocated bytes; equivalent durability |
| W4 | API ingest → queue → 1/4/16 real workers → artifacts | Fixed batch completion, queue tails, no lost/duplicate outputs; shell hashing is diagnostic only |
| W5 | Edit → watch/rebuild → test a pinned upstream TS/JS app | Host-bind and named-volume latency separately; real dependencies, change propagation, tests/checksums |
| W6 | Compile/test/package a pinned Rust app plus another language | Clean/warm CI duration, successful tests and equivalent artifacts; CPU/memory; clean trials actually compile |
| W7 | Default buildx → loaded runnable images for two real apps | Uncached/warm/one-file incremental completion; contents and behavior; export/import/first-use included |
| W8 | Deploy identical multi-layer images from independent local registry | Pull-to-healthy including guest install; digests; app latency under load; cancellation/cleanup |
| W9 | 1/4/8/16 parallel real fixed-work build/test jobs as capacity allows | Valid jobs/min, p95 completion, artifacts, networks/volumes, logs, teardown/leaks; no timed busy loop |
| W10 | Interrupt/recover real service/database/queue work | Verified recovery, exact committed data, retries, recovered p99, cleanup; errors are not throughput |
| W11 | 12-hour mixed app/DB/queue/build/teardown qualification | No unexplained deaths/errors; complete outputs; memory/FD/disk trends; no raw churn-count speed claim |

Collect total engine CPU-seconds per unit of successful work, peak/steady
physical footprint, idle CPU/footprint and allocated storage where
meaningful. Count daemon, VM/VZ helper, guest, managed builder and owned
services. Add startup, idle wake, shutdown and reclaim-to-next-use cells;
do not trade a smaller idle screenshot for slower next-use.

`collect.py` uses native proc_pid_rusage CPU, actual ri_phys_footprint and kernel
start identity with explicit required-process coverage. Socket and dedicated VM
disk ownership plus unchanged open executable/boot assets identify the running
engine; build outputs alone do not. The subprocess sampler failed overhead
calibration and is retired from scored sampling. Native v3 passed short median
observer budgets on both engines; noisy individual pairs require stronger final
qualification. Historical resource wins remain superseded. Freeze numerical
idle/reclamation/storage/growth budgets before candidate selection.

#### Measurement rules

- **Pin and enforce inputs.** Parse `cases.toml` and `assets.lock` before
  work; the latter remains pilot until digest/source/dataset/tool locks
  are enforced. Record host/OS, power/thermal/load state, actual image
  architecture, OrbStack/config, CLI/Compose/buildx/BuildKit versions,
  source and executable hashes, guest assets, fixture hash, cache state,
  workload parameters and sampler version. Identify the actual running
  binary, including adopted daemons; HEAD alone is insufficient.
- **Separate the lanes.** Primary = normal installed/default user
  experience, with configuration disclosed. Controlled = equal resources
  and pinned identical BuildKit/driver to attribute costs. Neither lane
  substitutes for the other. Default W6/W7 losses remain red when the
  docker-container control wins. Do not credit BuildKit version changes
  to ctrs. An upgrade after freeze starts a new comparison version.
- **Same work and state.** Paired trials share seeds, bytes, requested
  load and cache semantics. Alternate AB/BA or use balanced randomized
  order. Cache-busting identity differs between pairs, not A/B engines.
  Assert clean build steps executed and warm reuse is correct. Use one
  identical multi-layer portfolio and independent local registry. WAN
  timing and independent per-engine rebuilds do not qualify.
- **Preserve user state.** Dedicated ctrs roots/sockets; unique owned
  containers/networks/volumes/builders/ports; explicit Docker endpoint;
  verified builder endpoint. No global image/build/system prune, context
  changes, shared-daemon restart, user container stop, or security/privacy
  changes. Cleanup verifies ownership, not merely an `np*` prefix.
  `--no-cache` measures uncached work, not an empty store or cold engine.
  Unavailable equivalent cold states remain missing.
- **Exclusive measurements.** Capture then stop only identified
  campaign-owned watch/churn jobs before scoring; never run them with
  W11. Quiesce campaign-owned non-tested load. User activity invalidates
  affected pairs or requires another window; do not kill it. Idle
  resident engines require a frozen policy that measures background
  activity and prevents cross-attribution. Never rebuild or replace a
  binary/asset underneath a running trial or soak.
- **Correctness first.** Nonzero exits, malformed/missing summaries,
  mismatched inputs, duplicate/incomplete pairs and integrity failures
  remain visible; failed runs exit nonzero. They cannot produce favorable
  ratios. Preserve failure counts and coverage denominators. Errors are
  not throughput; missing resources are not zero. Planned W10 outage
  errors must be distinguished from unexpected errors/recovery failures.
- **Consistent statistics.** Three pairs are pilots. Require at least
  ten valid complete pairs per qualified cell, identified by run and
  configuration plus pair ID. Display the median paired ratio and 95%
  bootstrap interval of that same median over whole pairs. Strict win:
  upper bound ≤0.95. Non-inferior: upper bound ≤1.03. Loss: lower bound
  >1.03, or a hard correctness failure. Otherwise inconclusive. Failure
  to show significance is not proof of parity. W11 has a separate
  reliability gate, not an ordinary ten-pair speed requirement.
- **No selection bias.** Freeze counts, invalidation rules, primary
  metrics and equal family weights before tuning. In the reviewed
  `cell_contract`, mark the selected application or recovery cells with
  `"primary_performance": true` for each W1–W10 family. The frozen digest
  covers the markers. Confirm selected changes with fresh independent
  batches. For family/aggregate CIs,
  resample whole paired batches, preserving related-metric dependence.
  Never average away a loss. If a holdout failure guides tuning, retire
  it as a holdout and freeze a fresh independent case for confirmation.

The corrected reporter is a descriptive audit aid, not an implementation
of every qualification gate above. A “strict win” statistical label does
not establish representative inputs, durability or physical accounting.


#### Finite reliability jobs and continuation

Short pilots unblock development. Full 12-hour-per-engine W11 belongs
once a candidate is frozen for qualification. A job has a run ID, binary/
input hashes, PID/start identity, fixed start/deadline, logs, results and
saved exit status. Preserve exit codes; never pipe launches through
`tail` and confuse an empty log with a running job. Do not extend/restart
a healthy soak just to fill turns. Rerun for a demonstrated failure or
an explicitly new candidate's qualification.

The [finite native supervisor](../bench/native/diagnostics/durable-job.md) now
provides at-most-once claiming, frozen input receipts, native process identity,
fixed deadlines and durable terminal status. The caller must enforce the freeze
gates and run persistent representative cycles; short subprocess tests do not
qualify W11. Missing status is indeterminate and never authorizes automatic retry.

While W11 owns the Mac, do review, source/fixture work or implementation
on noncontending resources without changing the job's binary/assets.
If nothing independent remains, wait for its completion event/deadline
through the execution harness instead of spending model turns polling.
Record one outcome, close the job and take the next queue item. A watch
that survived its finite budget is finished; more `alpine true` churn
cannot improve this scorecard.


### Needs environment

- W1 engine-cold and W10 whole-engine recovery require a disposable OrbStack endpoint. W11 requires admission before its two 12-hour legs. The shared endpoint remains with its users.
- W3 requires equivalent power-loss durability evidence. Host NAT work remains unattributed. W13 needs a tool with adequate headroom. An independent holdout remains open.
- Restore the pinned [W8 portfolio](../bench/native/fixtures/w8-v6/README.md) and prepare [W12](../bench/native/fixtures/w12/README.md) before their cohorts.

#### Linux tasks, in order

The host is the existing native x86_64 lane machine: Ubuntu 22.04.5, kernel
`6.8.0-1060-aws`, Docker 29.9.2 (frozen). Its evidence roots live under
`/home/ubuntu/ctrs-evidence/`.

1. **Copy the retained evidence off the VM before retiring it.** Copy every
   directory under `/home/ubuntu/ctrs-evidence/` to durable off-host storage,
   for example `rsync -a ubuntu@HOST:/home/ubuntu/ctrs-evidence/ <dest>/`.
   Then, at the destination, run `sha256sum -c` against each committed
   manifest in `docs/evidence/linux-*.sha256`, using the relative paths the
   manifests expect. Each evidence doc gives its own manifest's root. Record
   the destination, the file count and the verification output in a short
   addendum to this file. Do not build another preservation framework.
2. **Build the integrated runtime at current `main`.**
   `./scripts/setup-dev`, then `CARGO_ENCODED_RUSTFLAGS="" cargo xtask linux
   --arch amd64`. Record the SHA-256 of `target/linux-x86_64/release/ctrs` and
   `ctrs-init`. Run `make test` and `make lint`. As root, run
   `cargo test -p ctrs-init --target x86_64-unknown-linux-musl`; it must
   include the three new `layers::tests` compressible-layer regressions.
3. **Run the integrated Linux runtime suite in owned, disposable state.**
   Repeat the procedure in
   [linux-integrated-runtime-2026-11-22.md](evidence/linux-integrated-runtime-2026-11-22.md),
   using `~/ctrs-evidence/linux-integrated-20261122/restore-owned.sh`:
   - start ctrs through `bench/native/linux/ctrs-engine.sh start`;
   - run the isolated Docker daemon in a private netns, with its own
     containerd, roots and socket, and no default bridge;
   - run `tests/linux-host.sh` and `tests/kernel-features.sh` in a privileged
     container;
   - run `tests/e2e.sh` against each engine.

   Do not start, stop or reconfigure the host's `docker.service`. Compare with
   the `65b7bbd` result (ctrs 482/1/26, Docker 471/2/30). Classify each
   failure with evidence, as before (host VRF module, Docker's AppArmor mount
   denial). Report nonzero exits as nonzero.
4. **Run the compression regression on a Linux host.** With ctrs running:
   `CTRS_SOCKET=<sock> CTRS_LAYER_ROOT=/var/lib/ctrs/layers
   tests/layer-expansion.sh`. That is the host lane's layer store; read it as
   root. The `zstd-refusal-cleanup` check that the Mac had to skip must pass
   here.
5. **Linux lane performance: nothing more is queued.** H3 stays at C/B 0.773
   [0.707, 0.786] and is still C/D 1.164 [1.036, 1.180] against Docker.
   - Do not restart these finished investigations:
     - the W2 candidate loop;
     - the three rejected HTTPie residual attempts;
     - W5's observer/cadence investigation;
     - exhausted W13 headroom configurations.
   - The W3, W12, resource-accounting and networking limitations stay open
     and stated.
   - Registry vsock, relay-batch and the readiness logging landed after the
     2026-11-22 Linux cohorts and are reverted again, so the Linux runtime
     matches what H3 measured. The one exception is the boxed `decoded()`
     reader in the layer install path. A one-cohort HTTPie first-use check at
     the new SHA is optional, not required.
6. Record results in the relevant dated evidence and update this roadmap.


### Execution boundary and non-goals

Use dedicated owned roots, sockets, containers and builders. Do not touch shared daemon configuration or Docker contexts. Do not pool Linux and macOS samples. No UI, Kubernetes, remote control plane, WSL, emulation, cross-ISA builds or VMM rewrite without a demonstrated application bottleneck. Production defaults follow decisions, not branch-retirement merges.

### Reference

[Benchmark harness](../bench/native/README.md), [performance evidence](evidence/native-performance.md), [decisions](decisions.md), [W12 and W13 evidence](evidence/native-w12-w13-2026-11-18.md), [reconciliation](evidence/main-reconciliation-2026-11-23.md), and [TODO.md](../TODO.md). Historical progress and raw artifacts that were deleted require remeasurement; Git retains the earlier written record.

#### Existing workloads

D is installed-default and M is the resource-matched control. These rows describe their recorded binaries; the newer `b5ec34b` measurements and open qualification limits are in Baseline above. No cell is qualified.

| ID | Workflow | Spec | Impl | Functional (this host) | Compared (this host) | Critical result (this host) |
| --- | --- | --- | --- | --- | --- | --- |
| W1 | Compose up API+PG+Redis, restart | yes | yes | yes, warm v3 on both engines and a cold ctrs admission | D: `base-20261122T093654-6f3a` (10/10 warm pairs) | Verified restart 0.686× [0.675, 0.698], initial roundtrip 0.848× [0.719, 0.912], and footprint 0.419× [0.387, 0.429] were strict wins. CPU accounting is incomplete due to host NAT. Equivalent engine-cold comparison remains open. |
| W2 | API fixed work, published port | yes | yes | yes (both lanes) | D: `base-20261123T034853-15d4` (10/10 pairs, 50,000 requests, both engines 9 vCPUs) | **Measured CPU per request loss** 1.2881× [1.2701, 1.2956] before uncharged host NAT. p99 0.6264× [0.6183, 0.6338], request rate 0.7510× [0.7469, 0.7571] and footprint 0.1461× [0.1449, 0.1486] were strict wins. At one client, CPU/request was 0.3915× [0.3765, 0.4155] in ten admitted pairs, with host NAT CPU uncharged.. At four clients, CPU/request was 1.4620× [1.4276, 1.4726] before uncharged NAT in ten admitted pairs.. At 16 clients, ten admitted pairs still showed a measured CPU/request loss of 1.1529× [1.1393, 1.1583] before uncharged NAT. · [Historical comparisons](evidence/native-w2-ipi-2026-11-18.md) |
| W2 | API fixed work, container-to-container | yes | yes | yes (installed defaults) | D: `base-20261123T033422-bb7b` (10/10 pairs, 50,000 requests, both engines 9 vCPUs) | **Measured CPU per request loss** 1.1162× [1.1056, 1.1244] with zero ctrs host NAT connections and both guest load clients included. p99 0.4428× [0.4375, 0.4454], request rate 0.5652× [0.5556, 0.5695] and footprint 0.1538× [0.1500, 0.1554] were strict wins in this cohort. At one client, CPU/request was a strict win at 0.8464× [0.8338, 0.8538] in ten admitted pairs.. At four clients, the CPU/request ratio was 1.1900× [1.1786, 1.2035] in ten admitted pairs.. At 16 clients, ten admitted pairs still showed a CPU/request loss of 1.0560× [1.0517, 1.0628]. |
| W2 | API saturation, published port at 1 client | yes | yes | yes, exact persisted writes and zero request errors | D: `base-20261123T020744-c034` (10/10 pairs) | Throughput ratio 0.2852× [0.2779, 0.2963], p99 0.1403× [0.1329, 0.1413] and sampled footprint 0.1520× [0.1511, 0.1529]. Measured CPU per success 0.3781× [0.3733, 0.3997] remains incomplete before charging host NAT CPU. |
| W2 | API saturation, container-to-container at 1 client | yes | yes | yes, exact persisted writes and zero request errors | D: `base-20261123T015720-c637` (10/10 pairs) | Throughput ratio 0.4367× [0.4292, 0.4423], p99 0.2276× [0.2240, 0.2401] and sampled footprint 0.1531× [0.1504, 0.1548]. Measured CPU per success was a strict win at 0.8282× [0.8138, 0.8415] with zero ctrs host NAT connections. |
| W2 | API saturation, published port at 4 clients | yes | yes | yes, exact persisted writes and zero request errors | D: `base-20261123T014658-81a6` (10/10 pairs) | Throughput ratio 0.7586× [0.7558, 0.7655], p99 0.5400× [0.5310, 0.5494] and sampled footprint 0.1513× [0.1493, 0.1544]. Measured CPU per success lost at 1.4543× [1.4454, 1.4691] before uncharged host NAT CPU. |
| W2 | API saturation, container-to-container at 4 clients | yes | yes | yes, exact persisted writes and zero request errors | D: `base-20261123T013630-f6a6` (10/10 pairs) | Throughput ratio 0.5669× [0.5482, 0.5751], p99 0.3680× [0.3622, 0.3762] and sampled footprint 0.1524× [0.1502, 0.1544]. CPU per success lost at 1.1817× [1.1612, 1.1973] with zero ctrs host NAT connections. |
| W2 | API saturation, published port at 8 clients | yes | yes | yes, exact persisted writes and zero request errors | D: `base-20261123T012518-8a0d` (10/10 pairs) | Throughput ratio 0.7446× [0.7395, 0.7496], p99 0.6234× [0.6120, 0.6299] and sampled footprint 0.1500× [0.1484, 0.1513]. Measured CPU per success lost at 1.2752× [1.2565, 1.2862] before uncharged host NAT CPU. |
| W2 | API saturation, container-to-container at 8 clients | yes | yes | yes, exact persisted writes and zero request errors | D: `base-20261123T011451-df53` (10/10 pairs) | Throughput ratio 0.5709× [0.5576, 0.5770], p99 0.4520× [0.4378, 0.4574] and sampled footprint 0.1521× [0.1494, 0.1554]. CPU per success lost at 1.1189× [1.0899, 1.1363] with zero ctrs host NAT connections. |
| W2 | API saturation, published port at 16 clients | yes | yes | yes, exact persisted writes and zero request errors | D: `base-20261123T010350-c7eb` (10/10 pairs) | Throughput ratio 0.6928× [0.6892, 0.6972], p99 0.5400× [0.5312, 0.5551] and sampled footprint 0.1504× [0.1496, 0.1529]. Measured CPU per success lost at 1.1248× [1.1154, 1.1483] before uncharged host NAT CPU. |
| W2 | API saturation, container-to-container at 16 clients | yes | yes | yes, exact persisted writes and zero request errors | D: `base-20261123T005321-6ac0` (10/10 pairs) | Throughput ratio 0.5554× [0.5497, 0.5606], p99 0.3959× [0.3926, 0.4054] and sampled footprint 0.1553× [0.1529, 0.1563]. CPU per success is inconclusive at 1.0265× [1.0189, 1.0449] with zero ctrs host NAT connections. |
| W2 | API fixed offered rate, published port | yes | yes | ctrs passed, OrbStack missed scheduled slots | D: `base-20261122T093101-7063` (0/2 valid pairs) | Both engines completed 10,000 exact requests in each leg. The OrbStack legs exceeded the 10 ms start-lag budget on 53 and 41 slots. The stop rule fired and timing comparisons remain unmeasured. |
| W2 | API fixed offered rate, container-to-container | yes | yes | both engines missed scheduled slots | D: `base-20261122T093306-1b10` (0/2 valid pairs) | Both engines completed 10,000 exact requests in each leg. OrbStack had 8 and 19 late slots, and ctrs had 0 and 1. All 28 had an in-flight predecessor at the lateness deadline. The stop rule fired and timing comparisons remain unmeasured. |
| W3 | PG transactions, checkpoint, restart | yes | yes | yes, exact 300 transactions per leg | D: `base-20261122T130640-24d2` (10/10 pairs) | Commit p95 0.069× [0.061, 0.082] and engine CPU per transaction 0.145× [0.135, 0.168] are durability-unverified. Restart timing is inconclusive. Both ctrs sync modes recovered exact data after guest relation ENOSPC and backing-file allocation failure on a private host APFS volume. Equivalent host durability remains open. |
| W4 | Queue workers 1/4/16 | yes | yes | yes, 12,000 exact jobs and 24,000 artifacts across both engines | D: `base-20261122T143625-9f92` and `w4-confirmation-2ce01ca3` (10/10 pairs each) | Both runs cleared the descriptive strict-win bounds for worker phase time, queue p95/p99, CPU per job and sampled footprint at all three worker counts. The repeat used the same source and a different executable hash. Exact-binary confirmation and isolated OrbStack footprint remain open. |
| W5 | Marked esbuild watch (bind, volume) | yes | yes | yes, 2,400 exact edit results per cohort | D: `base-20261122T123236-7047` and `w5-confirmation-2fe3db15` (10/10 pairs each, 60 edits per mount) | Both runs found non-inferior edit p50 and p95 and strict wins in setup and sampled footprint on both mounts. CPU per edit was non-inferior on bind and a strict win on volume. The repeat used the original signed executable on a separate ctrs store and shared OrbStack. Isolated OrbStack footprint and fresh signed release confirmation remain open. |
| W6 | Default-builder Rust+C CI build | yes | yes | yes | D: uncached `base-20261122T063709-0627` and primed `base-20261122T102417-474d` (10/10 pairs each, both engines 9 vCPUs) | Uncached physical footprint loss 1.364× [1.182, 1.485], Rust 0.944× non-inferior, zlib 0.524× strict win. Primed cached build and load strict wins for both applications, Rust 0.476× [0.448, 0.483] and zlib 0.448× [0.446, 0.461]; primed physical footprint inconclusive at 1.152× [0.949, 1.288]. CPU accounting is incomplete due to host NAT. The independent 5,632 MiB repeat reproduced the footprint reduction, but zlib missed the timing bound. |
| W7 | Default buildx → loaded images | yes | yes | yes, exact runtime receipts across engines and cache states | D: network-resolved `base-20261122T170828-8009` and offline `base-20261122T172448-ffd0` (10/10 each) | All 12 timing cells cleared the descriptive strict-win threshold in both cohorts. Offline uncached Hyperfine 0.883× [0.867, 0.897], HTTPie 0.793× [0.779, 0.804], sampled footprint 0.599× [0.563, 0.613]. Build CPU still lacks host NAT accounting. The vsock diagnostic passed the exact offline cells with zero recorded NAT connections. A subsequent OrbStack comparison stopped at the disk floor after six complete pairs. Separately, identical imported HTTPie first-use time was 0.848× [0.827, 0.876] across ten pairs. |
| W8 | Pull-to-healthy from local registry (w8-v6 portfolio) | yes | yes | yes, both engines and content states, with and without API load | D and M: ten complete pairs per content and load condition in each lane | No-load pull-to-health was 0.546× [0.505, 0.549] retained and 0.433× [0.420, 0.464] derived. Under load it was 0.453× [0.419, 0.460] in the corrected retained repeat and 0.414× [0.384, 0.430] derived. Matched pull-to-health upper bounds ranged from 0.356× to 0.593× across four controls. Derived-load p99 remains inconclusive. Host NAT CPU was uncharged. |
| W9 | Parallel fixed build/test jobs | yes | yes | yes, all four concurrency levels on both engines | D: `base-20261122T101434-f89b` and `w9-confirmation-c30e65e8` (10/10 pairs each) | The rebuilt release reproduced the strict-win direction for batch time, p95, CPU per job and sampled footprint at all four concurrencies. At 16 workers, the repeat batch-time ratio was 0.206× [0.196, 0.214]. OrbStack used a shared endpoint and its resident footprint changed between cohorts. |
| W10 | Interrupt/recover service/DB/queue | yes | yes | yes, exact API/DB/queue and owned ctrs engine recovery | D: API, database and queue (10/10 pairs each) | API recovery loss 1.239× [1.195, 1.315], DB recovery strict win 0.342× [0.301, 0.415], queue recovery strict win 0.451× [0.438, 0.459]. Recovered p99 and sampled footprint cleared the strict-win threshold in all three conditions. Measured CPU/success lost at 1.167× for API and 1.302× for database. Queue CPU/job cleared the strict-win threshold at 0.521× [0.513, 0.553]. Whole-engine parity needs isolated OrbStack. |
| W11 | 12 h mixed reliability | yes | yes, v5 worker and v6 portfolio | yes, short runs with 12 exact ctrs cycles and 11 exact OrbStack cycles | n/a | ctrs exceeded the short footprint and active-backing growth budgets. OrbStack exceeded the backing budget twice, with a recurring cycle-eight jump confirmed in APFS private bytes. OrbStack exceeded the footprint budget in the first run and passed it in the repeat. Uncached disk with online discard and explicit trim still exceeded both growth budgets. Durability admission and both 12-hour legs remain open. |

The installed-default W2 saturation grid has ten admitted pairs at each of
1, 4, 8 and 16 clients on both paths. The independent raw audit matched
1,504,565 acknowledged writes to persisted rows across 5,009,975
successful requests. Both fixed offered-rate cells still need admitted
cohorts.

The installed-default fixed-work grid has ten admitted pairs at each of
1, 4, 8 and 16 clients on both paths using signed release `99db1aa`.
All 160 legs matched their engine's executable identities and the shared
API, portfolio, SQL seed and client pins. All ctrs legs matched the guest
boot assets. The raw
equal-work audit verified 8,000,000 requests and 2,403,504 acknowledged
writes with zero errors. The eight-client cohorts from the earlier
`5cac40d` runtime remain separate historical evidence.

#### Filesystem and networking coverage (2026-11-18 steering)

W12 v2 full-bind completed ten installed-default pairs on 2026-11-22.
The workflow ratio was 1.2999 [1.2883, 1.3223], with measured CPU at
1.1630 [1.1593, 1.1725] and sampled physical footprint at 0.3606
[0.3455, 0.3871]. The v2 mixed-layout cohort also completed ten pairs.
The workflow was non-inferior at 0.9990 [0.9887, 1.0026], with an
inconclusive install interval and a strict footprint win. The ten-pair
v2 all-volume cohort had non-inferior workflow time at 0.9915
[0.9880, 0.9986] and non-inferior CPU, with a strict footprint win.
Both watch cohorts are complete.
The upgraded mixed-layout receipt passed a native admission pair with
all four exact build outputs and both discovered tests.
The table retains W12 timing history from the previous workspace fixture.

| ID | Workflow | Spec | Impl | Functional | Compared | Notes |
| --- | --- | --- | --- | --- | --- | --- |
| W12 | Shared workspace (Kutt v2.7.4, 2,830 packages, 92,306 files, 532 MB): offline install, build, typecheck, Jest discovery, rebuild, edit and branch restore | yes | yes (`w12-v2`) | yes, all three layouts on the signed release | D: 10/10 pairs per layout | Critical full-bind loss. Workflow ratio 1.2999 [1.2883, 1.3223], offline install 2.1055 [2.0701, 2.1621], and install verification 4.1610 [4.0605, 4.5087]. Mixed workflow 0.9990 [0.9887, 1.0026] and all-volume 0.9915 [0.9880, 0.9986] were non-inferior. The full-bind install verifier issued 91,875 birth-time stat requests in one traced leg. Missing-path lookups during install mostly overlapped other FUSE requests. · [Earlier experiments](evidence/native-w12-w13-2026-11-18.md) |
| W12-watch bind | `tsc --watch` (fs.watch backend), host-side edits including atomic replaces and five-file bursts | yes | yes (`w12-watch-v4`) | yes, 120 exact results per leg | D: `base-20261122T131311-6799` (10/10 pairs) | **Whole-trial engine CPU loss** 1.186× [1.170, 1.215]. Offline install accounted for most of the extra setup CPU in a two-pair breakdown. Edit p50 0.881× [0.838, 0.931] strict win, p95 0.971× [0.939, 1.026] non-inferior, sampled footprint 0.269× strict win. |
| W12-watch volume | Same edit plan with `docker exec` edits to a named volume | yes | yes (`w12-watch-volume-v2`) | yes, 120 exact results per leg | D: `base-20261122T135713-1c0c` (10/10 pairs) | Descriptive strict wins in edit p50 0.725× [0.705, 0.767], edit p95 0.763× [0.716, 0.805], measured engine CPU 0.859× [0.843, 0.877], and sampled physical footprint 0.287× [0.281, 0.325]. |
| W13 | Artifact transfer up/down: published port, container↔container, container→Mac; 1 and 4 streams; byte-exact receivers | yes | yes (`w13-v2`) | yes | D: seven cells; M: published-port upload; rx64 (patch 0005): three host→guest cells | critical. **Splice build (`4fdff1d`): published-port download 0.93 [0.92, 0.94] tool-limited (was 1.64–1.78× loss), upload 0.69 tool-limited, container→Mac upload 0.95 [0.94, 0.97] tool-limited (was 2.23×); ctrs time 0.56× / 0.77× / 0.43× its previous build with OrbStack unchanged (`base-20261120T000004-f614`, `base-20261119T235251-7eb8`, `base-20261120T000743-a0eb`). Every guest→host cell is now at the tool's ceiling, so no win is claimed. Container→Mac download (Mac→container bytes) regressed to 1.21 spliced and is back to 1.06 [1.01, 1.18] inconclusive with that direction copied (`ade0b80`, `base-20261120T030035-4a43`; pre-splice 1.04).** Before: **Guest→host loss, reduced:** over the NAT relay and legs (protocol 9), container→Mac upload 2.23× (was 7.0×), published-port download 1.64× (was 5.1×); every ctrs trial records its transport (nat/nat_leg 30, vsock 0). One NAT flow caps near 1.9 GB/s here. Host→guest after patch 0005: published-port upload 1.02 (parity) over vsock; the leg-only build regressed it to 1.14×; `439b14e` (client bytes over vsock) restored 0.96 [0.85, 1.07] inconclusive, CPU/GiB 1.17× loss (`base-20261119T134339-6c08`); Mac→container 1.03 over vsock and 0.99 [0.97, 1.02] tool-limited over NAT (`base-20261119T133649-3bc7`, non-regressing, not a win), 4-stream upload 1.25 loss. Container↔container **win** 0.82 ([evidence](evidence/native-w12-w13-2026-11-18.md)). Controlled egress unsupported (no owned endpoint) |
| W13-overlap | Published-port upload alongside W2 | yes | yes (v6 portfolio, verified overlap) | yes, both engines | D: `base-20261122T073402-7351` (10/10 pairs, both engines 9 vCPUs) | **Measured CPU loss** 1.097× [1.051, 1.158] before uncharged host NAT. Footprint 0.748× [0.653, 0.782] strict win. API p50 0.975× non-inferior. API p99, request rate and transfer goodput inconclusive. The older 5-vCPU cohort recorded p99 1.70× with different image pins. |
| W14 | Connection lifecycle: fresh, persistent, streaming, cancel, idle-resume, reconnect | yes | yes | yes, exact buffered v4 results in all six modes | D: all six v4 modes (10/10 each) | Fresh p50 1.331×, p95 1.425× and CPU 1.170× lost. Persistent p95 0.829× was a strict win and cleanup 1.279× lost. Streaming p99 lateness 1.393× [1.260, 1.541] lost. Post-cancel response 0.422× was a strict win. Resume p50 and reconnect p99 were inconclusive. Host NAT CPU remains outside the counters. |
| W3-v4 | Persistent storage: meaningful dataset, sustained read/write/checkpoint, declared working set and durability | yes | yes (pgbench fixed work) | no | D: `base-20261119T170441-5abe` (10/10 pairs, per-pair quiet wait) | D: durability unverified. Diagnostic ratios favor ctrs: rw tps 0.46 [0.45, 0.48], rw p95 0.27, checkpoint 0.41, restart 0.33, ro tps 0.81, CPU 0.81, footprint 0.064. Pgdata allocation ratio is 1.0001. The direct guest `fdatasync` probe (2,000 × 4 KiB writes to a named volume, three runs per engine) measured OrbStack p50 at 0.6–2.0 ms and ctrs at 0.26–0.28 ms. Host flush semantics require separate evidence. |

W13 v3 admission verified exact bytes in all twelve configurations.
Both engines missed the twofold tool-headroom requirement in every
configuration.
The combined native receiver, sendfile and socket-buffer controls
also missed Mac headroom. In the guest, four-stream native bridge
transfers all exceeded half of the corresponding native loopback
rate.

The separate W14 backlog-128 confirmation admitted ten fresh-connection
pairs with no listen overflows or long stalls. p95 and p99 were 0.731×
and 0.651×. Measured CPU per response was 1.234× [1.209, 1.247]
before host NAT CPU.
The vsock setup diagnostic localized the largest measured elapsed
interval to connection establishment. The follow-up localized it
inside the framework call and completion interval. Caching the
socket device missed its CPU target.

Existing DNS, UDP, IPv6 and host-access checks are correctness tests
(`tests/e2e.sh`, `conformance/`), not performance cells. `bench/net/*.py`
(CTRS-17) streams a repeating pattern without content hashes and reports
Mbps only. It is not reusable as a verified-transfer metric.

#### Correctness findings from fixture work (2026-11-18)

- **Bind-mount file-change notification (fixed 2026-11-18; see W12-watch).** Mac-side edits under
  a ctrs bind mount produce no guest inotify events at all. A raw inotify
  probe tried save, atomic replace, create, rename and delete on a
  `-v <mac dir>:/w` mount. OrbStack delivered events for all five; ctrs
  delivered none. Native watchers (chokidar/nodemon, `tsc --watch`,
  webpack, vite) therefore never react to Mac edits on ctrs unless they
  poll. Virtualization.framework virtiofs carries no host change
  notifications, and ctrs has no forwarding mechanism. Proposed fix (needs
  owner approval: wire-protocol addition plus guest kernel patch):
  [design-bind-notify.md](design-bind-notify.md). W12-watch quantifies the
  effect.
- **Container→Mac half-close (fixed, `9940611`).** Over
  `host.docker.internal`, a container's half-close after about 1 MiB or more
  of data never reached the Mac service. Virtualization.framework drops the
  guest's vsock half-close after bulk data. Request/response protocols that
  half-close hung until timeout: Python at 1–256 MiB, busybox `nc` at
  64 MiB. Host-bound relays now frame the container's bytes on vsock port
  1032. The e2e check `host-internal-upload-eof` covers it. Guest
  initramfs and host binary identities change from this commit on.

- **W13 v1 capacity controls were invalid.** This host's Python is an
  OpenSSL-free build with software SHA-256 near 320 MiB/s. Receiver-side
  hashing capped host receivers and the host loopback control at 330 MB/s,
  below the measured paths, so every trial was tool-limited. v2 compares
  received bytes with the identical local artifact. Controls are now
  3.6–3.7 GB/s on the host and 4.7–6.3 GB/s in containers.

#### Ranked OrbStack deficits (this host)

The November 22 installed-default cohorts identify these losses. The
ordering gives priority to user-visible time, then build memory and engine
CPU. See the workload rows for the paired intervals, other metrics and
qualification gaps.

1. **W12 full-bind workflow.** Median paired workflow time was 1.300×
   and measured engine CPU was 1.163×. The offline install and verification
   walk account for about 71% of the workflow time gap. Both layouts that
   used volumes for dependencies and build outputs cleared workflow
   non-inferiority. The native inode-cap repeat verified headroom at
   both settings. Each reached about 105,000 VM descriptors, and
   whole-workflow differences were under 0.54 s.
   The notification-loss diagnostic removed 121,674 init lookups
   but left the traced install near twice the mixed-layout time.
2. **W10 API recovery.** Time to the first exact read was 1.239×. The
   gap accrued after the start command returned. The refusal trace
   found two 250 ms expiries before the first exact read. The 50 ms
   candidate passed its ctrs screen at 0.643× recovery time.
   Against OrbStack it reached 0.823× recovery time and 1.180× measured
   CPU per successful response. CPU blocked promotion.
   The excess was present before the interruption and after recovery
   in every pair at both TTLs.
3. **W6 uncached build memory (older binary; not reproduced at `b5ec34b`,
   0.402).** Sampled peak physical footprint was
   1.364×. In the quiet-window diagnostic, guest balloon pages increased
   while the VM helper's footprint stayed within 0.7 MB per leg.
   At the 5,632 MiB ceiling, image export accounted for most of the
   added zlib wall time in the three slowest repeat pairs.
4. **W12 bind watch and guest-direct W2 CPU.** Whole-trial watch CPU was
   1.186×, with the excess concentrated in setup. W2 CPU per verified
   request was 1.131× on the guest-direct path. Both cohorts had zero ctrs
   host NAT connections. Offline install accounted for 19.33–20.15
   of the 28.56–29.04 extra measured watch setup CPU-seconds. W2's
   leaf samples and guest interrupt counts point to excess wakeup work.
5. **CPU losses with incomplete host accounting.** Measured engine CPU
   per successful operation was 1.302× for W10 database recovery, 1.250×
   for W2 published-port fixed work and 1.167× for W10 API recovery.
   Total measured engine CPU was 1.097× for W13 overlap. These counters
   omit ctrs host NAT CPU.

W11 exceeded the short resource-growth budgets on both engines. Online
discard reduced ctrs backing growth in an eight-cycle screen. Both
online discard and uncached VZ disk backing still missed the backing
and physical-footprint limits. The 12-hour reliability gate remains
open.

W7 peak footprint is inconclusive,
and earlier guest-to-host bulk transfer was tool-limited. The
[November 20 observations](evidence/native-w12-w13-2026-11-18.md#ranked-measured-deficits)
retain the previous workload versions and their limitations.

`--pid host` is accepted and ignored by ctrs (no PidMode handling). That is
a compatibility gap and is not scored.

## Later

- CTRS-11: qualify the benchmark pyramid when the host is ready. See [TODO.md](../TODO.md).
- CTRS-13: reproduce and repair the ARM64 platform case under emulation. See [TODO.md](../TODO.md) and [ARM64 evidence](evidence/arm64-build.md).
- CTRS-14: investigate kache reading the sparse guest disk. See [TODO.md](../TODO.md).
- CTRS-15: decide the optional firewall backend and policy. See [TODO.md](../TODO.md).
- CTRS-16: pin guest kernel and benchmark sources. See [TODO.md](../TODO.md).
- N-2 / CRAB-7: qualify crabtables on the native production kernel and nftables pair before cutover.
- N-3: run the Intel host boot smoke; N-5: qualify Rosetta on macOS 15 when available.
- N-4: owner decides public release, notarization and the license-text question; the guest kernel source offer must accompany distributions.
- CTRS-21 follow-up: investigate unexplained daemon deaths when a surviving crash or Apple evidence is available.
- CTRS-14 follow-up: requalify h12tiny-server with a transport-neutral comparison; retain the incumbent until then.
- CTRS-17 follow-up: qualify vzNAT after the Local Network grant.
