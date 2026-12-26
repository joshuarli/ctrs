# Architecture — the headless fork, as of CTRS-07

Verified against git state after CTRS-06/07 deletions. This is a reading map, not a design doc; keep it accurate as slices land.

## Workspace

| Crate | Role |
| --- | --- |
| `ctrs` | host daemon + CLI (`crates/ctrs/src/`); Docker Engine API 1.54 (minimum 1.40) on a local Unix socket; external `docker` CLI delegation |
| `ctrs-init` | guest agent (PID 1): clone3, cgroups v2, namespaces, mounts, seccomp, netlink, exec/reap |
| `ctrs-vmm` | VMM backends: `apple.rs` (macOS, Virtualization.framework, `VZNATNetworkDeviceAttachment`) and `process.rs` (Linux native, agent as root child, vsock↔unix sockets) |
| `ctrs-proto` | bounded host↔guest wire protocol + version negotiation |
| `ctrs-dns` | DNS question decoding and response encoding (Hickory) shared by the guest resolver and the host relay |
| `ctrs-zstd` | Reading a zstd stream of any number of frames, shared by the guest's unpacking and `docker load` |
| `ctrs-image` | OCI resolution, registry client (h12tiny-client-sync), content-addressed blob store |
| `xtask` | build orchestration: `guest`, `kernel`, `disk`, `host`, `linux`, `all` |

Deleted in CTRS-06/07: `ctrs-win`, `ctrs-share-proto`, `crates/ctrs/src/ui/`, `wsl.rs`, `ui/` tests and assets, `brand/`, `about.*`, the `window` cargo feature, all desktop dependencies (`objc2-app-kit`, `objc2-web-kit`, `objc2-core-text`, `gtk`, `webkit2gtk`, `javascriptcore-rs`, `rustls`, `webpki-roots`, `rcgen`), the Wi-Fi `ctrs share`/`ctrs Cloud` upload paths, the container-domain (`*.ctrs.localhost`, TLS CA) machinery, the `~/ctrs` NFS Finder mount, USB passthrough, the Kubernetes (`k3s`) surface, the Linux-machines surface, `ctrs setup` (docker-context creation, LaunchAgent, `/etc/resolver` install), the updater, the Builds/history window surface and BuildKit's unused host-side helpers. CTRS-10 additionally removed: the Windows-cfg arms in `main.rs`/`buildwith.rs`, the WSL path translation in `binds.rs` (with its `wslpath`/`/etc/wsl.conf` handling; the `-v` source parser is path-only now), `diag/report.rs`'s Finder reveal (`/usr/bin/open -R`), and `scripts/ctrs-linux.sh`.

## CLI surface (after CTRS-07)

`ctrs daemon`, `ctrs build-with [docker|ctrs]`, `ctrs diag …`, plus Docker's commands delegated to the external `docker` CLI against the daemon socket (`DOCKER_HOST=unix://…`, `DOCKER_CONTEXT` stripped). Nothing elsewhere creates a docker context.

The accepted [native client campaign](roadmap.md#campaign-native-docker-compatible-client)
adds `ctrs client` (`crates/ctrs/src/docker_client/`) as an independent
consumer of public Docker protocols, qualified against Docker's CLI and
reference engine. It is opt-in and incomplete: commands that `COMMANDS` in
`docker_client/mod.rs` marks `Serve::Native` or `Serve::Group` run natively,
it hosts plugins, and every other Docker command fails explicitly. [client-compatibility.md](client-compatibility.md)
holds its results. Existing routes keep delegating until their native
replacements pass; the new path must not fall back to Docker. Upstream Compose/buildx remain
plugin binaries, with native plugin hosting and provisioning qualified on
an installation without a Docker executable. The delegation audit below
describes the current implementation, not a requirement to retain it.

## Host daemon, `crates/ctrs/src/daemon/`

- `api.rs` — Docker Engine API 1.54 surface, versioned down to 1.40 as moby versions it; request routing, ~30 resource families. ctrs-specific routes: guest IP, resources, proxy setting, system df.
- `http.rs` — hand-written HTTP/1.1: keep-alive, Content-Length + chunked, chunked responses, upgrades for `attach`; thread-per-connection; `MAX_BODY` 8 MiB for JSON endpoints, streamed bodies at any size.
- `engine.rs` — the container lifecycle state machine (create→start→stop→remove), persisted records; `ops.rs` — API-facing operations; `filters.rs`, `names.rs`, `time.rs`, `logfile.rs`, `health.rs` — supporting pieces.
- `network.rs` — user networks + IPAM state. `ports.rs` — published TCP/UDP; `dns.rs` — the guest-relay resolver path (`serve_relay` over vsock; the `*.ctrs.local` loopback server is gone); `proxy.rs` — proxy config for registry pulls; `mirror.rs` — registry mirror config; `hostetc.rs`, `hostopts.rs` — host configuration touchpoints.
- `volumes.rs` — named/anonymous volumes + bind mounts; `binds.rs` — bind-mount path safety.
- `pulls.rs` — OCI pull flow; `builder.rs`, `builds.rs`, `buildwith.rs` — BuildKit builder provisioning (`ctrs-build`, docker-container) and the plain-`docker build` builder choice (headless; kept).
- `access.rs` — socket permissions/credentials boundary (Linux root + group mode); `vmcpu.rs`, `vmlink.rs` — VM CPU/memory and vsock link; `usage.rs` — resource accounting.
- `ssh-agent` forwarding to the guest/vm stays (`ports::serve_ssh_agent`, `SSH_AGENT_PORT`): headless-relevant, not Finder/UI.

## Engine integration points

- macOS (Apple silicon only; Intel Macs are not supported, see [decisions](decisions.md)): ad-hoc signed `ctrs` binary with entitlement `com.apple.security.virtualization`; `cargo xtask host` does both. Boots `guest/out/Image` (`cargo xtask kernel`, 7.3.7) with `initramfs.cpio` (`cargo xtask guest`); data disk `data.img` (`cargo xtask disk`). One VM, many containers. `CTRS_PAGE_SIZE=16k` boots `guest/out/Image-16k` instead (`cargo xtask kernel --page-size 16k`). `CTRS_HUGEPAGES_2M`, `CTRS_HUGEPAGES_1G` and `CTRS_NUMA_NODES` add boot parameters (`crates/ctrs/src/guest.rs`, `KernelOptions`).
  The ext4 data disk holds named-volume contents as well as image data. An
  unmountable disk aborts guest startup. The VZ attachment uses Cached + Fsync,
  which does not guarantee flushing the drive's internal cache to permanent
  storage. Normal restart checks do not establish host power-loss durability.
  The framework fails a write the Mac cannot store as a virtio-blk I/O error,
  which makes ext4 abort its journal. So the guest holds the disk's new blocks
  to the Mac's free space less 2 GiB through ext4's `reserved_clusters`
  (`crates/ctrs-init/src/linux/data_disk.rs`), reading that free space under
  `/mnt/mac` at the directory the host names on the kernel command line. A
  disk whose superblock records an error mounts read-only. The host reads the
  same superblock for `/info`, `ctrs engine status` and its log
  (`crates/ctrs/src/data_disk.rs`), and `ctrs engine check-disk` and
  `repair-disk` run the Mac's e2fsck on APFS clones of the disk
  (`crates/ctrs/src/disk_check.rs`; decisions, 2026-12-05).
- Linux: no VM; `ctrs-init` runs as root on the host kernel; namespaces/cgroups directly.
- Transport: host↔guest over vsock; published ports relayed (vsock fast path or IP path).
- Delegation: `ctrs run`/`ps`/… exec the external `docker` CLI with `DOCKER_HOST=unix://<socket>`, `DOCKER_CONTEXT` stripped (`crates/ctrs/src/docker.rs`, `crates/ctrs/src/client.rs`).

## Wire protocol (after CTRS-07)

`ctrs-proto` carries: daemon↔agent lifecycle (create/start/exec/stop/remove/update/pause/stats/top/listening/logs), image storage, networks/routes/detach, copy (`docker cp`), DNS relay, memory pressure, volume/bridge removal, usage. The FS-view messages (`FsStat`/`FsList`/`FsRead`) and `UsbNodes` are deleted; `FsEntry` remains only for `docker cp`.

## Unpacked layers

The guest unpacks each layer once, into `layers/<blob hex>`, and stacks it for every container that uses it. A layer stays while an image record or a lease keeps its blob (`Store::with_kept`) or a container uses it (`Engine::with_used_layers`); whoever is about to use one holds it with a lease before asking the guest for it. When blobs are freed the engine has the guest free the other layers (`Engine::collect_layers_soon`, `Msg::CollectLayers`); an agent older than protocol 15 does it at its next start (`Msg::RetainLayers`). Decisions, 2026-12-26.

## Volume data left behind

A removal drops the volume's record, then has the guest delete the data (`Engine::forget_volume`). The guest says how each deletion ended (`Msg::VolumeRemoved`; an agent older than protocol 16 does not), and `VmLink` answers for those the guest did not live to answer. Data that stays is logged, and `volumes::LeftBehind` keeps what the engine knows of volume directories without a record: from failed removals, and from every `Msg::Usage` the guest sends. `ctrs engine status` (`GET /ctrs/left-behind-volumes`) and `/system/df` (`LeftBehindVolumes`) report it. Nothing deletes it. What is left of a volume `data` whose deletion failed is in the volume directory `data.removed-1` from then on, so a new `data` starts empty; `docker volume create data.removed-1` has the files back, and a `docker volume rm` of that tries again. The guest takes the first such name without a directory, and doesn't know the host's records: a volume that somebody made with exactly that name and has not used yet would get the files. Decisions, 2026-12-26.

## On-disk state

`vm.json` (CPUs/memory) lives in the diag state dir; the image/VM data root is `CTRS_DATA_DIR` or `~/.local/share/ctrs/data` (0700, enforced on open). No migration planned; `CTRS_*` env vars stay compatible (D2). `CTRS_STATE_DIR` redirects the diag state dir for tests and `CTRS_DATA_DIR` for all image/VM state (`docs/decisions.md`).

On a Linux host the agent's data is always under `/var/lib/ctrs`, so `CTRS_DATA_DIR` moves the records away from it. The daemon gives its data directory an id (`engine.id`) and starts the agent with the directory and the id in its environment. The agent keeps them in `/var/lib/ctrs/owner` and refuses others (`owner.rs` in `ctrs-init`) before it waits for the running agent's lock, and again under the lock, before it sweeps, deletes or says `Hello`. The daemon gets `Error` in place of `Hello` and returns its text to whoever needed the engine. Data without an owner is the first engine's, unless the daemon says that it looks like another's (`Records::open` in `guest.rs`, `Engine::has_recorded`), which it looks at once, when it makes the id, and keeps in `engine.doubt` until an agent takes the engine. In a VM the data disk is in the data directory, so none of this runs there.

A record file (`containers.json`, `volumes.json`, `networks.json`) that can't be parsed is kept beside the new one as `<name>.unreadable` (then `.unreadable.2` and on), and the engine starts without what it holds (`daemon::read_records`). While a `containers.json.unreadable` is there, the engine deletes no container logs, writable layers or unpacked layers for lack of a record (`Engine::records_whole`), and `docker image prune` and `docker volume prune` are refused. To recover, stop the engine, put the repaired file back and remove the `.unreadable` ones; to give up on it, remove them and the next start frees the data.

## Restart policy

`--restart always|unless-stopped|on-failure` re-runs an exited container after a delay of 100 ms that doubles with each failure in a row, up to a minute (`restart_backoff` in `engine.rs`). A run of 10 s or more ends the row, as in Docker, so a server that crashes once in a while is back at once, and so does a start by `docker start` or `docker restart`. A run that exits with code 0 ends it too: its own delay is still the one that was due, the next one is 100 ms. The row is kept in `containers.json`, so a crash loop goes on where it was after a daemon restart. `RestartCount` is another number: only a start by hand sets it back. `on-failure` additionally honors `--restart-max-retries`; `unless-stopped` and `always` re-run even after an exit code 0. Pinned by `conformance/failure.sh` S8 (RestartCount ≥ 2 under a crash loop).

## External delegations (audit, CTRS-10)

Every process the engine or its CLI spawns, and what to make of it. Test-only spawns (Linux ACL tests use `useradd`/`userdel`/`groupadd`/`groupdel`) and build tooling (`xtask` spawns cargo/docker/codesign for the build) are excluded.

| Spawner | Binary | Why | Verdict |
| --- | --- | --- | --- |
| `docker.rs` (`ctrs ps`/`run`/…) | external `docker` CLI on PATH | Docker's own commands, delegated: `DOCKER_HOST=unix://<socket>`, `DOCKER_CONTEXT` removed, argv untouched | current transitional delegation; tested with a stub CLI (argv + env); native migration is in the roadmap |
| `builds.rs` (`ctrs build-with ctrs` / first `docker build`) | `docker buildx` | BuildKit builder provisioning for `docker build`: `buildx version → inspect → rm --keep-state → create`. The builder is addressed by **endpoint** (`unix://<socket>`), never a docker context; ctrs never creates one | current delegation; C2 must remove this dependency from native-client provisioning; no context created (CTRS-10) |
| `service.rs` | `ps` | `ctrs engine status` RSS/uptime readout | OS helper |
| `service.rs` | the `ctrs` binary itself | `ctrs engine start` spawns `ctrs daemon` in its own process group | self; not a delegation |
| `disk_check.rs` | `e2fsck` from PATH, else Homebrew's `e2fsprogs` keg | `ctrs engine check-disk` and `repair-disk` check and repair APFS clones of the stopped engine's data disk | user-installed tool; its absence is an error that names `brew install e2fsprogs` |
| `guest.rs` | `/usr/bin/tar` | unpacks the packed 1 TiB `data.img.tgz` template (holes preserved as sparse) | OS helper; fails loudly if missing |
| `ports.rs` | `/usr/sbin/lsof` | names the non-ctrs process holding a published port, in the "already allocated" error message | macOS integration; absence just drops the detail |
| `ports.rs` | `/bin/launchctl` | `getenv SSH_AUTH_SOCK` when the daemon wasn't started from a shell that has it | macOS integration; `SSH_AUTH_SOCK` env takes precedence |
| `proxy.rs` | `/usr/sbin/scutil --proxy` | macOS proxy settings for registry pulls | macOS integration; absence = no proxy |
| `ctrs-vmm` (`process.rs`) | `ctrs-init` (the initrd) | Linux host: the guest agent as a root child process | own runtime, not a delegation |

Nothing spawns `git`, `curl`, `ruby`, `python3`, `open`, `find`, or a shell to *do the engine's work*; shelling out is not a control path. The remaining delegations are: (1) Docker's CLI for Docker's commands, (2) optional macOS system-info probes that degrade gracefully, (3) `ps` for process state, (4) e2fsck for the offline data disk check and repair. There is exactly one privileged external command surface (`ctrs-init` on Linux, by design).

## Verification map

| Surface | Tool |
| --- | --- |
| Unit/integration | `cargo test --workspace` |
| Engine round-trip | `conformance/smoke.sh` |
| Layer collection | `cargo test -p ctrs --test layer_collection` (the daemon, a registry and a guest agent played by the test; Linux, root), `ctrs-init` `layers::tests` and `copy` tests |
| Two data directories on a Linux host | `cargo test -p ctrs-init --test real_engine data` (real daemons and agent in namespaces of their own; root), `ctrs-init` `owner::tests` |
| API conformance | `conformance/run.sh` + fixtures (D1) |
| Docker-CLI e2e | `tests/e2e.sh` (adapted to scratch env in CTRS-08) |
| Native client | `cargo test -p ctrs --test client_offline` (fake engine, Docker CLI 29.10.0 answers in `tests/client/expected/`); `tests/client/run.py` four cells — needs a reference and a ctrs engine |
| Linux host proof | `tests/linux-host.sh` — needs Linux; qualified on one x86-64 Alpine host (N-1 closed, [decisions](decisions.md)) |
| Firewall | netns fixtures in `conformance/fixtures/` (CTRS-11/13) — needs the guest VM or Linux root |
| Guest kernel options | `guest::kernel_option_tests`, xtask `page_size_*`; `tests/guest-memory.sh` (huge pages, hugetlbfs, NUMA) and `tests/sched-fifo-progress.sh` in a container — need an engine |
