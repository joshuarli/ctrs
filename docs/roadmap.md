# Roadmap

This is the single plan for this repository: all current and future work, and the handoff for resuming it. **Status** is the live queue, highest priority first; the campaigns below hold each long-running goal's plan and acceptance. Finished work is recorded in [decisions.md](decisions.md) and the topic docs, not here. "Resume the roadmap" means take the first open item in **Status**.

## Status

### Staged workspaces and XVMM (2027-01-01)

Run these two tracks independently. Keep VZ in production, Linux native by
default, and normal Docker binds live. No Smol Studio comparison or libkrun
backend. The earlier integration queue and hosted Mac hold below still apply.

1. **P1, staged workspaces.** [Work ticket](../work/tickets/CTRS-1084217163088224051190067182213045187.json).
   The [FD baseline](evidence/workspace-fds.md) reproduced host descriptor
   growth on a VZ bind. [Native workspace transfers](workspaces.md) now
   stream into a fresh volume, move changes either way against a recorded
   baseline, refuse conflicts and unsafe guest output, and finish after an
   interruption. Read-only inputs and separate caches passed. Real Rust and web
   builds gave the same results as live binds while adding one host descriptor
   instead of thousands. Keep large dependencies in their own read-only volume,
   which made the web build faster than a bind. Reject driver
   options since local volumes can bind host paths. Never export at shutdown.
   Killed transfers and a full guest disk recover by running the command again.
   The rg fork's `make linux` is the first fleet build to use one, and builds on
   [release 67658343](https://github.com/joshuarli/ctrs/releases/tag/release-6765834376479a743da8f1140ede1eeac1b07b2d),
   the first with `workspace`. Next time it on a quiet Mac. Use APFS clones
   only for eligible host copies where a measured benefit justifies them.
2. **P1, trusted XVMM trials.** [Protocol and Docker trials](evidence/xvmm-guest.md)
   passed on Threadripper x86-64 KVM with PCI and Apple Silicon HVF. The
   experimental build uses a private disk and socket with no host share.
   Use XVMM 4b59ed5 or later. Offline Rust and web builds passed on HVF in
   concurrent disposable workers with journaled disks, including one killed
   mid-build and restarted, with the same results as VZ. The Rust build also
   passed on KVM. Reading a volume back is slower than on VZ, but XVMM's
   roadmap closes performance work until its correctness gate passes. Raise its
   1 GiB limit on HVF guests when a build needs it. Replace the host-share free-space guard before relying on a
   sparse disk. ctrs's own [arm64 and x86-64 kernels](evidence/xvmm-guest.md#ctrs-kernels)
   boot there too. The [trial record](evidence/xvmm-guest.md#ctrs-kernels) holds the
   disk size, restart and interrupted shutdown results that XVMM's qualification of
   the ctrs guest (XVM-22) asks for. Keep the existing wire protocol and derive any shared backend
   interface from working integrations.
3. **P2, fleet qualification.** An `--internal` network is now
   [closed by the firewall](firewall.md#forward-both-families), with denied
   paths tested; before, a container with `NET_ADMIN` could add a route and
   leave it. Fetching from chosen hosts goes through a proxy on both networks.
   Build an allowlist into ctrs only when a worker needs one. The rg fork's
   fleet build takes its toolchain image by digest and its crates from its
   lock file. A guest's
   `sync` now [reaches the host's disk](evidence/xvmm-guest.md#real-builds-in-disposable-workers)
   under XVMM, and on Linux one cgroup limits and counts a worker. Before
   expanding trust, cut a host's power for real, review isolation and find a
   limit for a Mac. Consider VM checkpoint/restore only if disk branches are
   insufficient. Defer lazy restore, S3 mounts and live migration until
   a consumer needs them.

### Handoff, 2026-12-27

Work on everyday faults (stock Docker CLI, Compose, Linux hosts) stopped on the owner's word. What was merged ends with #197, at 01c6963f. What follows is finished and not merged, but for number 2; a second agent read all of it and found no fault.

**Merge in this order.** One pull request each, once every hosted check is green. Only the first two have one. Each branch from number 3 on holds number 1 and the branches before it. All of them, number 1 too, were made before #197: merge main into a branch first, which goes without a conflict in each, and run its tests again on the new head.

| # | Branch and head | What it changes |
| --- | --- | --- |
| 1 | #194, `fix/ctrs-everyday-9`, aee16a2ab3081ddd0e5a30d67ff50fc5bed10f23 | links follow the container they name; `distribution inspect` |
| 2 | #197, `fix/ctrs-registry-login`, 1270ec9e4b777f4eddf7698977fa9a9bc485220b | **merged**, every hosted check green: a registry login goes to that registry alone, by scheme, host and port. No release has it yet |
| 3 | `fix/ctrs-everyday-10`, 0d8019d4b6b666cc4e8650a1a3bdea588ede6b5e | last log lines after a killed engine, `--restart always` after a stop, deleted bind folders made again, `Mounts` in inspect |
| 4 | `fix/ctrs-everyday-11`, fbd7c2cf53d4276b6450184a7486fd98eaadf485 | an exec beside a pause, a start while an engine is stopping, networks that can't be made |
| 5 | `fix/ctrs-exit-code`, 7aa2957a8219e47f01080b44bf86eeb5daf605aa | the exit code of a very short container; scripts could take a failure for a success |
| 6 | `fix/ctrs-agent-loop`, a5e22244c24de812593fecb14cedfaf4873e97c1 | a slow start holds up no other command; **protocol 23** |
| 7 | `fix/ctrs-everyday-13`, d4732a48ec8b8cb13d6d26c1e78104f19c7ab49e | long messages between engine and agent; **protocol 24** |
| 8 | `fix/ctrs-everyday-14`, 0726bfc3e93e0ce70a5f8e063436b3d8b67c30fc | `top` in a process of its own, a kill that fails says so; **protocol 25** |
| 9 | `fix/ctrs-everyday-15`, 01dfc06b2840d3bc86d513e8dbeb5a977e45f3da | Compose goes on through a restart, unmounts hold nobody up |
| 10 | `fix/ctrs-everyday-16`, 0e878bfc896c687023ae303a4e318fbb5128524a | new volumes are filled faster, a volume that may still be mounted is kept |
| 11 | `fix/ctrs-everyday-18`, a974c86c6367a2f158815ef7ff7ca72bd7035ea3 | ports and `--internal` networks as in Docker |
| 12 | `fix/ctrs-everyday-19`, f2d1c5466781b0faf1889ba42714c5bee1d6f447 | the default syscall filter as in Docker 29.5.2 |
| 13 | `fix/ctrs-everyday-20`, 164283eefc45b0ccb09c7bc64b9fc48cdaefc718 | 172.17.0.1 answers from every bridge network |
| 14 | `fix/ctrs-everyday-21`, e7ea70f30ccc7b8e4c5f0f66dac9dc8a1c6c2b9a | system files that are not all UTF-8 are read |
| 15 | `fix/ctrs-everyday-22`, 2dc3f25c97fcc0f3184a00b663ba3e8cfc078a6b | device folders, odd mount paths, a start without a cgroup tree |

**Protocol.** Main speaks 22. An engine works with an agent from 12 up to its own number, so running containers go on over an update; an older engine never works with a newer agent. Another change of the protocol takes 26, or these three move.

**Tell users** in the pull requests: containers made before number 3 keep their old behavior for a deleted `--mount` folder until they are made again; from number 11 on, a published port needs a network that is not internal; `docker stop` can still answer before the container's files are on the disk (CTRS-283).

**Tested:** on Linux x86-64, each head: the workspace tests, the tests with a real engine (59 at the last head), stock Docker CLI and Compose cases before and after, kill and power-cut runs. **Not tested:** nothing ran on a Mac with a guest. Hosted checks ran for #194, all green but "Test (macOS)", which was cancelled for want of a machine and takes "CI evidence" down with it, and for #197, all green, the Mac too. Builds with BuildKit, limits that need cgroup controllers, IPv6 and `docker compose down` were not run; a safety check stopped the last.

**Next step:** merge main into #194, run all its checks, the Mac's too, merge it, then go down the table. Before a release, try on a Mac with a guest: loading and starting a large image beside a running container, a new volume filled from it, health checks, a restart of a `--rm` container, published ports, a deleted bind folder, and `docker exec` while another container is slow to start.

**Open choices of the owner:**

- Cancelled Mac checks: decision:CTRS-288/macos-check; the fleet's macOS hold applies.
- CTRS-283 stop durability: decision:CTRS-283/stop-durability.
- CTRS-284 Linux 32-bit support: decision:CTRS-284/linux-32-bit. Both tickets remain in the TODO of branches 10 and 12 and are not on main yet.
- Public BuildKit image pull: decision:CTRS-287/buildkit-image. The live tests for CTRS-278, CTRS-279 and CTRS-281 need this separately; independent engineering can continue.

#159 (CTRS-259) is another writer's and was left alone.

**Owner, 2026-12-18: ctrs is reopened for sustained work.** It is the container engine every dev environment runs on, and no other agent holds it. ctrs's macOS work runs on m1-max, so macOS gates are not deferred. Fleet CI speed (Stuff STUF-225, P0) still comes first across the fleet.

Landed 2026-12-18: #111 (CI critical path 440 to 311 s warm), #112, #113, #114 (CTRS-15), #115, #116 (`release-4a262b94` qualified on macOS arm64; Linux amd64 had one ECR 429 blocker, since fixed by CTRS-253), #117 (CTRS-247, 249, 250, 251), #120 (CTRS-191 layer streaming, protocol 13; CTRS-140 and CTRS-207 measured and closed), #126 (CTRS-257 evidence gate in XSH, CTRS-258 build-container caches), #127 (CTRS-253, 255, 256), #128 (CTRS-252), #129 (CTRS-254: build context 0.79× at the default log level) and #130 (the bench harness test that broke main CI). Open, each with its blocker:

- L1 needs an SSH entry for the Ubuntu AWS host.

1. **Sustained fleet use.** [Release 7d96729](https://github.com/joshuarli/ctrs/releases/tag/release-7d96729a1c1dbfd9c8843b26466eb4b8fa8c1a90) is installed on m1, m1-max and threadripper with matching protocol 13 assets. Check persistent workloads, named volumes and BuildKit cache reuse across upgrades. Capture stopped and never-started container records before the next maintenance window.
2. **CI speed.** Bring ctrs's slowest CI job toward the fleet target of about 8 minutes at p90 ([Stuff roadmap](https://github.com/laputa-systems/stuff/blob/main/docs/roadmap.md)). #131 took kache from its pinned release instead of a `cargo install` in each ARM64 qualification job: one run each, trigger-to-green 373 to 285 s, cross-amd64 255 to 192 s, the qualification cases 93–124 to 79–99 s. The workspace compile in the build job varies 116–158 s on identical inputs.
3. **Performance.** Start with [CTRS-259](#named-volume-writes). Buildx's own 8 KiB macOS send buffer now limits build context transfer (CTRS-254 decision).

Observed, not yet a ticket: on threadripper under load, a buildkit builder stalled with `no such job` and hung at `listing workers`. It has not been reproduced; file it with a reproduction.

Deferred or excluded:

- **Performance reopened by the owner (2026-12-18).** Prioritize sustained fleet workloads. CTRS-140, CTRS-191, CTRS-207 and CTRS-254 are done. Scored measurements need a quiet host: on m1-max they wait until no CI, correctness or qualification lane holds it. Further [Smol Studio](#smol-studio-headless-shootout) runs are not scheduled.
- Kubernetes stays excluded.
- N-4 public distribution: decision:CTRS-286/public-release, decision:CTRS-286/notarization and decision:CTRS-286/license-text. **CTRS-15 decided (coordinator, owner-delegated 2026-12-18): remove** the unused typed firewall policy, the crabtables adapter and its feature, and the h12tiny pilot. Both pilots were kept behind flags after negative or unqualified results, neither ships, and the handwritten `netlink.rs` and `http.rs` paths are the qualified ones. Their evidence stays in `docs/evidence/` and history. CTRS-214 is a fact of threadripper's kernel, not an engine defect.
## Campaign: Docker replacement compatibility

### Goal

A stock Docker CLI, buildx and Compose perform the relevant Linux-container workflows with the same observable behavior as the reference engine. The owner made this the primary milestone on 2026-11-28, ahead of performance. A request ctrs cannot honor fails clearly; that refusal is still a missing feature until it is implemented and qualified. Returning success, a routed endpoint or a passing performance workload is not evidence of compatibility.

Reference: Docker Engine 29 with its default containerd image store, run as the dockerd inside a ctrs devbox (`examples/devbox/`) on the same guest kernel. Record the CLI, Compose, buildx, BuildKit, reference engine and ctrs identities with every result.

The devbox reference isolates engine behavior but shares ctrs's guest kernel
and Mac file transport. Matching failures there do not qualify a feature
that works on ordinary Docker hosts (for example CTRS-35's missing blkio
controllers). Add an independent native Linux Docker reference for kernel
effects and test macOS directly for bind files, notifications, networking,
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

### D2: Long Linux buildx load checkpoint

CTRS-248 passed the 4 GiB acceptance case on Linux x86-64 with
`release-7d96729` and Docker Engine 29.9.0. The earlier session expiry
on 772088f under load averages of 100–190 did not reproduce at the lower
load tested. No timeout change or alternate layer path was needed.

For each engine, use a disposable single-node docker-container builder
with the same BuildKit digest and an eight-CPU quota. Set `DOCKER_HOST`
to that engine's local Unix socket, unset `DOCKER_CONTEXT`, and use a
separate scratch `DOCKER_CONFIG`. Allow 60 GiB free for a paired run.
Leave live daemons and selected builders alone.

Materialize one 4 GiB input in a scratch build context. These constants
are public, test-only fixture inputs, not credentials:

```sh
# Run in an isolated scratch context with pipefail enabled.
dd if=/dev/zero bs=1048576 count=4096 status=none |
  openssl enc -aes-256-ctr -nosalt -nopad \
    -K 000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f \
    -iv 000102030405060708090a0b0c0d0e0f > payload
printf 'FROM scratch\nCOPY payload /ctrs248.bin\n' > Dockerfile
```

From the checkout root, set `CTRS_LOAD_BUILDER` to the builder name and
`CTRS_LOAD_CONTEXT` to the fixture directory. Run
`python3 -m unittest discover -s tests/qualification -p test_buildx_load.py`
on both endpoints. The case checks the input, runs Buildx `--load`, checks
the image platform and hashes the payload streamed out of a never-started
container. Without a builder the case skips.

If the session failure recurs, record the load and raw Buildx events.
Compare cold `--output type=docker,dest=…` exports, then `docker load -i`
on both engines using the same reference archive. Verify the payload
again to separate export, ingest and combined-session failures.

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

| Client | Reference Docker engine | ctrs engine |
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
before this gate.

## Campaign: Native performance

### Goal and state

Measure correct useful work, CPU, memory, storage, recovery and reliability on fleet workloads. Preserve durability. Compare Linux performance with dockerd separately. Docker Engine remains the compatibility reference.

The previous macOS comparison campaign ended on 2026-12-18. Its paired gates, setup instructions and rankings below are historical. They do not block development, qualification or releases. Prior reports are in tracked docs and archived scratch is on `archive/ctrs-scratch`.

### Named-volume writes

CTRS-259 tracks the guest-local overwrite gap. On the M1, truncating
1,000 existing 1 KiB files produced about 1,000 virtual block writes
before sync. In-place writes to the same files produced none before sync.
Both paths flushed twice on sync and wrote comparable byte counts on
the host. The operation changes the request count even with identical
final file sizes. The in-place control cannot replace truncation.

Recompiling the 195 Python modules in `bench/native` produced the same
pattern. Renaming a file over an existing destination produced one write
per file before sync. Renaming to a new path produced none. Both match
the replacement patterns protected by [ext4 auto_da_alloc](https://docs.kernel.org/admin-guide/ext4.html).
Keep that protection, cached VZ disk access and Fsync semantics.
Trace allocation and request batching at the virtual block device next.
Require equivalent output, recovery after interruption and a measured
fleet build improvement. The original cross-engine difference remains
unattributed.

### Smol Studio headless shootout

**State: closed 2026-12-18.** Executed under owner trigger 2026-12-17 with the owner-authorized focused follow-up; verdict and mechanism evidence in [the first pass](evidence/smol-studio-macos-m1-2026-12-17.md) and [the follow-up](evidence/smol-studio-macos-m1-followup-2026-12-18.md). Retained below as the reproducibility contract; the method text is the record of what was run. No automatic claim, scheduled run, or CI gate resulted, and no GUI, Kubernetes, new engine dependency, or production changes. Further runs only on Joshua's explicit instruction.

Question: is ctrs still the best headless Docker-compatible engine for the fleet, and what concrete mechanisms can it learn from the new Apache-2.0 Smol Studio/smolvm stack? Docker remains the compatibility oracle. Compare shipped usable engines, not a bare microVM versus an entire container engine.

- **Pinned donor:** [smol-machines/smol-studio](https://github.com/smol-machines/smol-studio/tree/d800ec81505c1bc47dc66c414fbdb1fee0ec09bb) at `d800ec81505c1bc47dc66c414fbdb1fee0ec09bb` (Studio 1.0.0 benchmark source). Resolve and record the exact packaged smolvm binary/version/hash and guest kernel, Docker Engine and BuildKit identities before runs; upstream's pinned engine image is `docker@sha256:4bbc7223f81db790097c6dea42fb93e05b8fead4f0431fbe6ccaba6e8473201c`. Pin ctrs main/release and all fixture inputs at trigger time; do not compare against stale ctrs results.
- **Headless setup:** use the upstream `smol-studio --prepare-containers` path (returns before GUI launch), then the stock Docker CLI on the explicit `smol` context/socket. See [workspace-start.sh](https://github.com/smol-machines/smol-studio/blob/d800ec81505c1bc47dc66c414fbdb1fee0ec09bb/benchmarks/application-performance/workspace-start.sh). Isolate HOME, DOCKER_CONFIG, SMOLVM_DATA_DIR, ctrs roots and sockets; count all necessary engine, VM, builder, mount-watcher and relay processes even if Studio exits. Verify no GUI is running and no silent fallback to another engine. No changes to the owner's default context, live workloads, or existing VM stores.
- **Method:** reuse `bench/native/pyramid.py`, `runner.py`, `cases.toml`, `collect.py` and existing evidence/reporting conventions; add only a thin Smol adapter and missing fixtures if required. Run on one quiet Apple Silicon Mac (M1 Max preferred), native arm64 images, same client/Compose/buildx versions, equal vCPU/RAM budgets, storage location and durability semantics. Separate shipped-default behavior from matched-resource results; document non-equivalent options. One engine at a time; pre/post `perf-gate-ready`, paired randomized/interleaved trials (at least ten pairs for scored cells), raw samples, medians/tails and paired confidence intervals. Separate cold engine, warm engine, cached/uncached image and builder states. Measure useful successful work, not merely command exit. A busy host is a blocker, not permission to publish a win.
- **Compact first pass:** cold engine-to-ready, warm run/exec/remove and idle wake; idle CPU, host physical footprint, allocated disk and energy; W1 Compose API/Postgres/Redis to verified health; W2 published-port latency/throughput and CPU per request; W3 durable Postgres writes/restart; W5 host bind metadata, small-file reads/writes and verified host-to-guest file notifications vs named volumes; W6/W7 clean and incremental real builds (including context upload and load-to-runnable image); W8 local-registry pull-to-ready; W9 concurrent build/test jobs. Include upstream [NGINX build and edit, named-volume fsync, bind and file watcher](https://github.com/smol-machines/smol-studio/tree/d800ec81505c1bc47dc66c414fbdb1fee0ec09bb/benchmarks) fixtures as cross-checks, not substitutes for fleet workloads. Re-run CTRS-250/251 bind identity and tar correctness cases on both engines; test Compose/Buildx compatibility and restart/recovery. No fast-but-wrong wins; unsupported/skipped/failed cells remain explicit. Optional Linux-native ctrs vs Smol KVM lane is separate, not evidence of Mac parity.
- **Deliverable:** one reproducible headless invocation using the existing harness and an evidence report under `docs/evidence/` with pinned identities, setup, exact commands, raw artifact paths, correctness results, absolute numbers, ctrs/Smol ratios and uncertainty, and attribution of meaningful gaps to source-level mechanisms (VM boot/idle, filesystem and notifications, networking/relays, engine/build path, resource reclamation). Profile only measured gaps; distinguish confirmed causes from hypotheses. Use existing parity threshold (paired 95% upper bound <= 1.03) for equivalent cells, but do not claim full W1–W11 qualification from this spike. End with a concise ranked recommendation: retain ctrs as-is, selectively adopt/reimplement useful mechanisms subject to licensing and invariants, or reconsider architecture if the evidence warrants it. No automatic rewrite, dependency adoption, or optimization campaign; owner decides next steps.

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

[Benchmark harness](../bench/native/README.md), [performance evidence](evidence/native-performance.md), [decisions](decisions.md), [W12 and W13 evidence](evidence/native-w12-w13-2026-11-18.md), [reconciliation](evidence/main-reconciliation-2026-11-23.md), and [work/tickets](../work/tickets). Historical progress and raw artifacts that were deleted require remeasurement; Git retains the earlier written record.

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

- N-5: qualify Rosetta on macOS 15 when available.
- N-4: decision:CTRS-286/public-release, decision:CTRS-286/notarization and decision:CTRS-286/license-text; the guest kernel source offer must accompany distributions.
- CTRS-21 follow-up: investigate unexplained daemon deaths when a surviving crash or Apple evidence is available.
- CTRS-17 follow-up: qualify vzNAT after the Local Network grant.
