# Development

Building ctrs from source, running it, and how it fits together.

## Linux development setup

On Alpine, Debian 13 or Ubuntu 26.04, from a fresh clone run:

```sh
./scripts/setup-dev
. "$HOME/.local/share/ctrs-dev/env"
make test
make lint
```

As a non-root user the setup escalates with `sudo` or `doas`. It installs
the distribution packages below and sets rustup's default host to the
musl triple (`<arch>-unknown-linux-musl`), so Rust builds and links as
musl on every distribution. Then it runs `scripts/dev-tools.xsh` through
`bootstrap/buildlib-tasks`, which is vendored from
[laputa-systems/buildlib](https://github.com/laputa-systems/buildlib/blob/main/docs/bootstrap.md).
The launcher fetches the static XSH runtime and the Buildlib modules pinned
in `bootstrap/buildlib-tasks.lock` and checks each one's size and SHA-256
before using it. `dev-tools.xsh` then fetches the Node pinned in
`sources.lock.json`, and from `.github/tools.lock.json` the owned CPython
(laputa-systems/python-build), the owned git (laputa-systems/git-build) and,
on Linux, the owned musl clang (laputa-systems/llvm-prebuilt-musl). On Debian
and Ubuntu these need the `musl` loader at 1.2.5 or newer, so Ubuntu 24.04 is
not supported. It links `python3`, `node`, `git`, `ar` (llvm-ar) and a
`cc` wrapper into `~/.local/share/ctrs-dev/bin`. `cc` runs that clang for
the musl target against a sysroot of the system's musl loader
(`~/.local/share/ctrs-dev/sysroot`), and is the linker Cargo uses for the
musl host. The sysroot has C headers only on Alpine, from `musl-dev`:
Debian's `musl-dev` depends on GCC, so on Debian and Ubuntu `cc` links but
does not compile C. Nothing ctrs builds on Linux compiles C. The Rust toolchain's `rustc` and `cargo` load
`libgcc_s.so.1` for `_Unwind_*`; `dev-tools.xsh` builds it from that
clang's libunwind and compiler-rt into `~/.local/share/ctrs-dev/lib`, and
setup-dev links it into the toolchain's `lib/`. No GCC, GCC runtime,
binutils or distribution clang is installed. Where the pinned Node
cannot run, it uses the distribution's `node` and says so.
`~/.local/share/ctrs-dev/env` puts these tools and Cargo on `PATH`; on
ARM64 it also sets `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=cc`,
because `.cargo/config.toml` links that target with `rust-lld` for the guest
build from macOS. Finally setup-dev installs the pinned Rust nightly
(`rust-toolchain.toml`) and the locked Cargo dependencies; rerun it after a
rustup update of that toolchain.
Both steps are safe to repeat. Run the setup again after clearing
`~/.cache/laputa-tools`, since the linked `python3`, `git` and clang live there. On an
Apple Silicon Mac, run `sh bootstrap/buildlib-tasks scripts/dev-tools.xsh`
on its own.

| Package | Consumer |
| --- | --- |
| make | `make test` and `make lint` |
| musl (Debian, Ubuntu) | the musl loader for the Rust host, clang, CPython and Node; 1.2.5 or newer |
| musl-dev (Alpine) | C headers for `cc` |
| ca-certificates, curl, tar, xz | rustup and the verified downloads |
| bash (Alpine) | `conformance/run.sh` and the shell scripts `make test` runs |
| nodejs (Debian, Ubuntu; Alpine on ARM64) | JavaScript fixture tests when the pinned Node cannot run or has no build for the host |
| docker.io / docker (only when `docker` is missing) | guest asset builds (`cargo xtask`) and engine integration tests |

To change the Node version, edit its entries in `sources.lock.json`, in the
[build repository lock format](https://github.com/laputa-systems/stuff/blob/main/docs/build-repos.md#pinned-inputs).
To change the XSH runtime or Buildlib modules, copy `bootstrap/` again from
the Buildlib release stuff's `fleet/policy/buildlib.toml` approves. To change
clang, Python or git, run `tools lock` as
[Buildlib's tools guide](https://github.com/laputa-systems/buildlib/blob/main/docs/tools.md)
describes, with `--lock .github/tools.lock.json`.

On a Linux host, as opposed to a container, `ctrs-init`'s
`dns::tests::every_forwarded_query_has_its_own_port_and_its_answer_goes_back`
binds `127.0.0.2:53`, so it needs root or
`net.ipv4.ip_unprivileged_port_start` at 53 or lower. Docker containers
already allow it.

Measured 2026-12-04 on ARM64 (Apple Silicon, ctrs engine) in pristine,
privileged `debian:13` and `alpine:3.22` containers, as root, from a clone
of the commit: setup-dev installs no `gcc`, `g++`, `binutils` or
`build-essential`/`build-base` (Debian's base image keeps only its
preinstalled `libgcc-s1`), rustc reports host `aarch64-unknown-linux-musl`,
and `cc` is the owned clang. `make test` built and ran every Rust target
with one failure on both, `linux::initlayer::tests::the_init_layer_is_dockers_over_the_image`
(its overlay mount returns EINVAL in a container); `origin/main` with
build-essential fails it the same way there. `make test-bench` passed
559 tests (17 skipped) and `make lint` passed on both. On Debian one
full-suite run also failed the timing test
`blocking_mode_holds_the_container_back_and_loses_no_line`, which passed
three of three isolated runs. x86_64 differs only in the triple and was
not rerun.

The musl cross-build also needs a Rust musl target; install it with
`rustup target add` for your architecture. No compiler cache or custom
linker is required for the default host tests.

## Build

Needs Rust. The guest kernel and disk template additionally need a Docker
engine (for the `debian:trixie` build container); any engine works.

```sh
CARGO_ENCODED_RUSTFLAGS="" cargo xtask guest   # guest/out/initramfs.cpio
CARGO_ENCODED_RUSTFLAGS="" cargo xtask kernel  # guest/out/Image      (needs a Docker engine)
CARGO_ENCODED_RUSTFLAGS="" cargo xtask disk    # guest/out/data.img   (needs a Docker engine)
cargo xtask host      # target/release/ctrs, signed with the virtualization entitlement
cargo xtask all       # guest + host
cargo xtask linux     # ctrs and ctrs-init as static musl binaries (Linux host build; see N-1 in docs/roadmap.md)
```

An experimental XSH guest task runs the same Cargo build and writes the same
uncompressed initramfs. On Linux, invoke it from the checkout root with the
pinned runtime:

```sh
CARGO_ENCODED_RUSTFLAGS="" sh bootstrap/buildlib-tasks scripts/guest.xsh build "$PWD"
```

The existing `cargo xtask guest` remains the default. The `pack INIT OUTPUT`
subcommand builds an archive from an existing init executable without running
Cargo. To compare the XSH and Rust writers offline, set `CTRS_XSH` to the
pinned runtime's executable, then run:

```sh
mkdir -p .work/tmp
TMPDIR="$PWD/.work/tmp" cargo test --offline -p xtask \
    tests::guest_xsh_matches_cpio_and_build_failure_behavior -- --ignored --exact
```

The comparison covers binary payloads and failure paths on Linux; it does not
qualify a guest boot or replace macOS guest-build qualification. The pilot
resolves Cargo from `PATH` and rejects init files too large for newc's 32-bit
size field; the Rust task embeds its invoking Cargo path and truncates that
field for oversized inputs.

`CARGO_ENCODED_RUSTFLAGS=""` is required on hosts whose global cargo config
injects `-B` flags for musl targets; see docs/decisions.md.

The guest kernel builds with Clang and LLD from the fleet musl image. Its
source tarball is the `linux` input of `sources.lock.json` (version, URL, size,
SHA-256): `cargo xtask kernel` fetches it on the host through
`sh bootstrap/buildlib-tasks scripts/fetch-input.xsh linux` into
`~/.cache/ctrs-inputs` (`CTRS_INPUTS_DIR` overrides), which refuses a
download that misses the pinned size or SHA-256, and mounts
it read-only into the build container. `build.sh` takes the version from
`KVER`, which `cargo xtask kernel` sets from the lock, and downloads nothing.
`scripts/ci/kernel-source.sh` (the GPL source archive) uses the same fetch. To
move to a new kernel, change that one entry; the fetch then needs the host to
run buildlib's pinned Python (see Linux development setup). The benchmark
source archives (`zlib`, `hyperfine`, `httpie`) and the Ubuntu benchmark host's
tools (`bench/install-ubuntu.sh`) are pinned in the same file.

`cargo xtask kernel --page-size 16k` builds the opt-in 16 KiB base-page
kernel, `guest/out/Image-16k`, beside the default one. Its config is
`ctrs.config` with `ctrs-16k.config` in place of the 4 KiB page line, and it
builds in its own `ctrs-kbuild-16k` volume. Release artifacts do not include
it.

Each volume keeps its extracted, patched kernel tree between builds, with a
stamp beside it that holds the digest of the patch series (names and text) the
tree has. A build whose series differs, or whose tree has no stamp, extracts the
pristine tarball again and applies the series, so editing a patch needs no manual
volume removal; a build whose series is the same keeps the tree and its objects.

The release workflow builds the arm64 guest assets at the release commit.
It packages them with `.github/workflows/scripts/package-guest.py`, preserving
the sparse disk template, as `ctrs-guest-aarch64.tar.xz` and, for installers
pinned to the older form, `ctrs-guest-aarch64.tar.gz`, both holding the same tar
stream. `.github/workflows/scripts/package-release.py` packages each binary as
`NAME.tar.xz` (one entry, mode 0755, owner 0, mtime 0) and `NAME.zip`, and
writes `SHA256SUMS` over every asset. `tests/release/test_package_release.py`
covers both scripts. See [Install](install.md) for the release procedure.

## Use

```sh
./target/release/ctrs daemon &              # serves ~/.local/share/ctrs/run/docker.sock; boots on first use
DOCKER_HOST=unix://$HOME/.local/share/ctrs/run/docker.sock docker run --rm alpine echo hello
docker buildx create --name ctrs-build --driver docker-container \
  --driver-opt default-load=true unix:///absolute/path/to/run/docker.sock   # for docker build
SOAK=600 CTRS_SOCKET=.work/tmp/smoke.sock tests/e2e.sh    # full suite + 600-run leak soak
CTRS_SOCKET=/var/run/docker.sock tests/e2e.sh             # Linux Docker baseline; use an idle test daemon
```

Docker's commands also work as `ctrs` commands, always against the daemon
socket whatever docker context is selected: `ctrs run`, `ctrs ps`, `ctrs
exec`, `ctrs logs`, `ctrs compose up`. They run the docker CLI with
`DOCKER_HOST=unix://…` and `DOCKER_CONTEXT` stripped. Nothing in the
daemon creates a docker context. A BuildKit builder is addressed by its
endpoint (`unix://…`), never by a context name.

Data goes to `~/.local/share/ctrs` (override with `CTRS_DATA_DIR`), logs to
`~/.local/share/ctrs/logs/` (the unit tests redirect them via `CTRS_STATE_DIR`), the
socket path defaults to `~/.local/share/ctrs/run/docker.sock` (override with
`CTRS_SOCKET`). The repository does not install anything system-wide
(`/usr/local/bin`, `launchd`, `/etc/resolver`); see docs/launchd.md for an
optional user service example.

### Guest kernel options

These let software be qualified against huge pages, NUMA placement and
16 KiB pages on macOS. All are off by default, and a default engine boots
exactly as before. The daemon reads them each time it boots the VM, so set
them on `ctrs daemon` and restart it (or let the VM sleep) to change them.
A malformed value or an oversized pool stops the VM from booting. The error
names the variable, and the daemon log and the failed request both show it.
Linux hosts use their own kernel and ignore these variables.

| Variable | Values | Effect |
| --- | --- | --- |
| `CTRS_HUGEPAGES_2M` | number of pages, default 0 | reserves 2 MiB huge pages at boot (`hugepagesz=2M hugepages=N`) |
| `CTRS_HUGEPAGES_1G` | number of pages, default 0 | reserves 1 GiB huge pages at boot (`hugepagesz=1G hugepages=N`) |
| `CTRS_NUMA_NODES` | 1 to 16, default 1 | splits guest memory into N emulated NUMA nodes (`numa=fake=N`) |
| `CTRS_PAGE_SIZE` | `4k` (default) or `16k` | boots `Image-16k`, the 16 KiB base-page kernel (build it first) |

```sh
CTRS_HUGEPAGES_2M=512 CTRS_HUGEPAGES_1G=2 CTRS_NUMA_NODES=2 ./target/release/ctrs daemon &
docker run --rm --cap-add SYS_NICE alpine numactl --hardware   # after apk add numactl-tools
```

- **Huge pages.** The pools come out of the VM's memory (`CTRS_MEMORY_MIB`
  or `vm.json`), and at least 1 GiB must stay unreserved. Reserved pages count
  as used memory, so the balloon leaves them in place. Anonymous
  `MAP_HUGETLB` mappings (`MAP_HUGE_2MB`, `MAP_HUGE_1GB`) need no setup, and
  without a pool they fail with `ENOMEM`. For hugetlbfs files,
  give a container a local volume:
  `docker volume create --opt type=hugetlbfs --opt device=nodev --opt o=pagesize=2M NAME`
  (or `pagesize=1G`).
- **NUMA.** Virtualization.framework describes no NUMA topology, so the guest
  kernel's NUMA emulation splits memory into equal nodes. The distance
  between them is 10, the same as a node's distance to itself, and every CPU
  appears in each node's `cpulist`. Placement is real: `mbind`,
  `set_mempolicy` and `move_pages` act on the nodes, and boot-time huge pages
  are spread across them. Under the default seccomp profile those calls need
  `--cap-add SYS_NICE`, as on Docker.
- **16 KiB pages.** Apple silicon implements 4 KiB and 16 KiB translation
  granules but not 64 KiB, so there is no 64 KiB kernel. Most arm64 images
  run unchanged (Alpine, Debian, Ubuntu, Python, Node and Redis's
  jemalloc). A program built for 4 KiB pages fails: for example, jemalloc
  configured `--with-lg-page=12` prints `<jemalloc>: Unsupported system page
  size` and crashes. amd64 images do not run: Rosetta fails with
  `rosetta error: unable to mmap ELF: 22`. Transparent huge pages are
  32 MiB, and the kernel then keeps 5% of memory free (`min_free_kbytes`).
  hugetlbfs defaults to 32 MiB pages, for which ctrs reserves no pool, so give
  the volume `o=pagesize=2M` or `o=pagesize=1G`.

`tests/guest-memory.sh` checks huge pages, hugetlbfs and NUMA placement in a
container. `tests/sched-fifo-progress.sh` checks `SCHED_FIFO` progress.
Both scripts' headers show how to run them. `tests/slow-reader.sh` checks
that an exec, an attach and `logs -f` whose client pauses for 20 s while the
process writes 1 GiB keep the daemon within 64 MiB of its idle memory and
still deliver every byte and the exit status (#134), and that a stop, an
`rm -f` and a restart after a crash are not held back by an attached client
that reads nothing, whose stream then ends with the daemon's error, and that
a client reading slowly long after the exit still gets everything (#135). It starts a private engine from `BIN` and needs
root on a Linux host, such as a VM.

### Cache compatibility-test setup pulls

Run `tests/lib/pull-mirror.sh start` against a private engine to start a
Docker Hub pull-through cache. Set `CTRS_TEST_MIRROR_PORT` to a free host
port and `CTRS_TEST_MIRROR_CACHE` to an absolute directory under `.work/`.
The engine needs `public.ecr.aws/docker/library/registry:2` locally first.
Set `CTRS_TEST_MIRROR=localhost:PORT` when running
`tests/compat-semantics.sh`. Its setup pulls use the mirror and keep the
image names the checks use. Keep the cache directory between runs. Run
`tests/lib/pull-mirror.sh stop` against the same engine afterward.
Check that `python3 --version` resolves to Python 3.10 or newer before
running the suite. The compatibility helpers use modern type annotations.

To run the `mirrors` section, configure the engine under test with
`CTRS_REGISTRY_MIRRORS=http://localhost:PORT` and set
`CTRS_TEST_MIRROR_SOCKET` to the socket of the engine running the cache.
`CTRS_TEST_MIRROR_IMAGE` selects the Docker Hub image the check pulls, and
the cache log then proves that the mirror served its manifest and its blobs.
Its default, `alpine:3.22`, is an image no other section pulls: the engine
fetches a blob from the mirror only when its store does not already hold it,
so an image another section pulled earlier leaves the checks seeing manifest
requests alone. The transfer section pulls `httpd:2.4-alpine`, which shares
its base layer, so the same image or a tag another section uses would hide
the blob request (CTRS-208). The section also removes the image from the
engine before it pulls it, so the order it runs in does not decide what it
sees. The section stops and restarts the cache to check upstream fallback.

For a Docker reference inside a devbox, relay the mirror port to its
loopback address so the same reference reaches the mirror from both engines.
The architecture pull, network probes and public seccomp profile still use
their public endpoints.

### Test-only engine settings

These are read once, when the engine boots, and exist so a suite can cover
a path the default does not take. They change no default and no on-disk or
wire format.

| Variable | Effect |
| --- | --- |
| `CTRS_TEST_NO_NAT_LEGS` | The engine starts no NAT relay and takes no NAT leg or VM NAT network connection, so published ports use the guest-initiated vsock fallback and `host.docker.internal` uses its vsock path. Set it on `ctrs daemon` and on `tests/e2e.sh`, which then fails unless every published and `host.docker.internal` connection in the run took a vsock path, and reads the counts from `GET /ctrs/relays` (CTRS-206). |

```sh
CTRS_TEST_NO_NAT_LEGS=1 CTRS_DATA_DIR=... CTRS_SOCKET=... ./target/release/ctrs daemon &
CTRS_TEST_NO_NAT_LEGS=1 CTRS_SOCKET=... tests/e2e.sh
```

## Running beside OrbStack

ctrs and OrbStack can run at the same time on one Mac. Each has its own VM,
socket, network and data, and ctrs changes nothing that OrbStack owns. The
checks below were run on 2026-11-28 on an 18-core, 48 GB Apple Silicon Mac
while OrbStack ran its Docker engine and an arm64 Linux machine.

| Shared surface | What ctrs does | Check |
| --- | --- | --- |
| Docker socket and context | Serves only `CTRS_SOCKET`. It never creates, edits or selects a docker context, and its Docker routes set `DOCKER_HOST` and remove `DOCKER_CONTEXT`. | `docker context ls` still marks `orbstack` as current. |
| `/var/run/docker.sock` | Never touches it. | `ls -l /var/run/docker.sock` still points at `~/.orbstack/run/docker.sock`. |
| `docker build` | While OrbStack is installed, ctrs leaves the CLI's `builder` alias and buildx's current builder alone. Only `ctrs build-with ctrs` routes `docker build` to ctrs. | `ctrs build-with` reports that OrbStack's builds stay OrbStack's. |
| Docker CLI state in `~/.docker` | The docker CLI, not ctrs, keeps per-endpoint buildx records there. A `docker buildx` command run with `DOCKER_HOST` set to ctrs rewrites `buildx/current` for that endpoint. The `orbstack` context still selects its own builder. | `docker buildx inspect` without `DOCKER_HOST` prints `Name: orbstack`. A separate `DOCKER_CONFIG` keeps the files apart. |
| NAT subnet and gateway | The VM's NAT attachment uses the macOS shared network, 192.168.64.0/24 with gateway 192.168.64.1. OrbStack uses its own networks, here 192.168.138.0/23 and 192.168.215.0/24. | `netstat -rn -f inet \| grep bridge` shows one bridge per subnet. Outbound fetches from both guests at once succeed. |
| Published ports | Refuses a port that another program holds on the same address, and names the holder: `port is already allocated (in use by OrbStack)`. | `lsof -nP -iTCP:PORT -sTCP:LISTEN` before publishing. See the caution below. |
| launchd | Installs no job. The optional user agent in docs/launchd.md is `dev.ctrs.engine`; OrbStack's jobs are `dev.orbstack.*`. | `launchctl list \| grep -i -E 'orb\|ctrs'` |
| DNS resolver files | Neither engine installs `/etc/resolver` files. The ctrs guest relays queries to the Mac's own resolvers. | `ls /etc/resolver` and `scutil --dns` |
| CPUs and memory | The VM gets all but one of the Mac's CPUs and 80% of its RAM; `CTRS_CPUS` and `CTRS_MEMORY_MIB` override both. OrbStack has its own settings, here 17 CPUs and 44 GiB. | `orb config show`, and the `VM booted` line in ctrs's `logs/daemon.log`. |

Caution: macOS lets an address-specific listener share a port with a
wildcard one, which Linux refuses. A ctrs `-p 127.0.0.1:8080:80` next to
OrbStack's `*:8080` starts without error. So does a ctrs `-p 8080:80` next
to an OrbStack machine's forward on `127.0.0.1:8080`. Connections then
reach one engine or the other depending on the address the client uses.
Publish ports that `lsof` shows free.

vCPUs are host threads, so both VMs share the Mac's cores. Each VM takes
memory as it uses it, and the two ceilings can add up to more than the Mac
has. When both run heavy work, lower one of them: `CTRS_CPUS`,
`CTRS_MEMORY_MIB` or `vm.json` for ctrs, `orb config` for OrbStack.

A second ctrs engine needs its own `CTRS_DATA_DIR`, `CTRS_SOCKET` and
`CTRS_STATE_DIR`. A data root serves one engine at a time, and a second
engine on the same root exits with `the data root … is in use by another
engine`. On a Linux host it also needs a `/var/lib/ctrs` of its own; see
[One data directory on a Linux host](install.md#one-data-directory-on-a-linux-host).

## Devbox: a long-lived arm64 Linux environment

`examples/devbox/devbox.sh` runs a privileged Alpine 3.23 container on the
ctrs engine with its own Docker Engine, buildx, git, python3, rsync and
e2fsprogs, the toolset of an OrbStack Alpine machine. Its `/work` and
`/var/lib/docker` are named volumes, so they live on the guest's ext4 data
disk: 1 TiB sparse and 67,108,864 inodes, shared with ctrs's own image store.
They are never on virtiofs. Inside it, `docker run -v /work/x:/w` binds a
path on that disk, and `docker build` and `docker load` produce linux/arm64
images.

```sh
export CTRS_SOCKET=$HOME/.local/share/ctrs/run/docker.sock    # the default
examples/devbox/devbox.sh create -v "$HOME/src:$HOME/src:ro"   # build the image, start, wait for dockerd
examples/devbox/devbox.sh exec docker run --rm alpine uname -m  # aarch64
examples/devbox/devbox.sh exec df -i /work
examples/devbox/devbox.sh shell
examples/devbox/devbox.sh stop
examples/devbox/devbox.sh start
```

- Options after `create` go to `docker run`. A read-only bind of a Mac
  checkout lets the devbox `git clone` or `rsync` it into `/work`.
- The devbox comes back when the engine restarts, unless you stopped it.
  Its Docker Engine gets 60 s to stop its own containers.
- `DEVBOX_NAME` names the container, its image and the prefix of its two
  volumes, so several devboxes can run side by side.
- `DEVBOX_PACKAGES` adds Alpine packages at `create`, for example
  `DEVBOX_PACKAGES="bash curl tar xz"`. To change them later, stop the
  devbox, `docker rm` the container and `create` again; the volumes stay.
- The script refuses any endpoint that does not identify as ctrs, so it
  cannot reach OrbStack's engine by mistake.
- Work inside the devbox counts against the ctrs VM's memory, 80% of the
  Mac's RAM by default; `CTRS_MEMORY_MIB` sets it.
- To delete it, run `docker rm -f devbox` and
  `docker volume rm devbox-docker devbox-work` with `DOCKER_HOST` set to the
  ctrs socket.

The guest kernel has no loop devices, so the devbox uses the data disk
directly rather than a loop-mounted ext4 image.

## Architecture

```
docker CLI ─┐
compose ────┼─ ~/.local/share/ctrs/run/docker.sock ─► ctrs daemon ── vsock ──► guest agent (PID 1)
buildx ─────┘    Docker Engine API          owns the VM              clone3 → container
```

- **VM**: Apple's Virtualization.framework, driven from Rust through objc2.
  A custom 10 MB kernel (`guest/kernel/`) built from allnoconfig. Rosetta is
  shared in over virtiofs and registered with binfmt_misc.
- **Guest agent**: a static Rust binary that is PID 1. One `poll()`
  loop serves the host, reaps children, forwards container output and
  relays ports. `docker cp` runs in forked children so a large copy never
  stalls it.
- **One agent thread**: the agent starts containers with a raw `clone3`,
  which skips musl's fork handlers, so the child is a copy of the calling
  thread alone. A lock another thread held stays held in it (musl's
  allocator lock: a start that waits forever before its command), and
  musl's `setgroups` and `setuid` there signal threads the child does not
  have and fail with a stale errno (`switch user: Not a directory`). A
  `fork` copies Rust's stdio and environment locks the same way. So the
  agent keeps one thread, and `sys::clone3` and `sys::fork`, its only ways
  to copy itself, refuse while `/proc/self/stat` counts more than one.
  Work that would stall the loop runs in forked children: layer installs
  (whose decoder thread starts inside the child), `docker cp`, the disk
  usage scan, the fsnotify writer and the data-disk trim. Nothing else in
  the agent or its dependencies starts a thread.
- **Containers**: one `clone3` straight into new namespaces and the
  container's cgroup (`CLONE_INTO_CGROUP`), overlayfs over layers unpacked
  on an ext4 data disk, `pivot_root`, capabilities and a seccomp filter.
  Networking is set up with hand-written rtnetlink and nf_tables messages.
  No runc, no shim, no dockerd.
- **Images**: pulled and pushed on the host, streamed into the guest once
  and unpacked there.

## Layout

| Path | What |
|------|------|
| `crates/ctrs` | the `ctrs` binary: daemon, Docker API, CLI |
| `crates/ctrs-vmm` | Virtualization.framework VM |
| `crates/ctrs-init` | guest PID 1, agent and container runtime |
| `crates/ctrs-proto` | host ↔ guest wire protocol |
| `crates/ctrs-image` | image references, registry client, blob store, archives |
| `guest/kernel` | kernel config and patches |
| `conformance/` | `smoke.sh` (engine round-trip), `run.sh` (API fixtures) |
| `tests/e2e.sh` | the Docker compatibility suite, against a running engine |
| `bench/arm64-build.sh` | the ARM64 build benchmark (equivalent-work A/B/C comparison; `--verify`, `--samples N --all-states`) |
| `tests/arm64-build.sh` | the ARM64-on-AMD64 qualification runner (`environment`, `compatibility`, `identity`, `platform`, `cross`, `lifecycle` cases) |
| `tests/linux-host.sh` | the Linux host build, driven in a privileged container |
| `tests/data-disk.sh` | the macOS data disk on a full Mac (host-space limit, read-only mode, `check-disk` and `repair-disk`), on a disposable APFS volume and a private engine |
| `xtask` | build tasks |

## Verification

The benchmark suite has one entrypoint, `python3 bench/native/pyramid.py`
(`list`, `check`, `run --tier edit|change|scenario` or `--name`, `--dry-run`);
full workloads run only when named. See `bench/native/README.md`
("Entrypoint"). For native performance iteration, use the explicit offline
component checks before broad suites:

```sh
python3.14 bench/native/runner.py check w2
python3.14 bench/native/runner.py check w8
python3.14 bench/native/runner.py check resources
python3.14 -m unittest discover -s bench/native -p test_checks.py -v
```

Choose only the component whose contracts changed, and run changed test modules
directly with native `unittest`. `runner.py check` rejects missing, unknown, or
`full` components. Each selection includes its component modules and the shared
`test_safety` boundary, requires a nonempty run with zero skips, and fails on
imports/discovery errors, test failures, or a 60-second timeout (maximum 300).
The gate does no build or engine setup. Full discovery previously took 13.477
seconds for 201 tests. The first W2 selection ran 32 tests in 1.630 seconds;
W8/resources costs and timeout adequacy remain unmeasured.

`make test` runs the Rust workspace tests and full Python discovery, as CI does on
pull requests; `make lint` refuses conflict-marker lines in tracked text files and runs `cargo check` over all targets with default features. The off-by-default `h12tiny` pilot feature is checked with `cargo check -p ctrs --features h12tiny --all-targets` ( `make lint` does not run it yet). The ceilings below govern
iteration inside a lane, not that gate.

Verification ceilings: **Edit** is a changed module plus `test_checks.py`;
**Change** is one explicit component check plus changed tests (60 seconds,
maximum 300); **Scenario** requires a named benchmark workload and separate
input/engine/resource authorization; **Full** requires explicit authorization
for the particular full workload. Full Python discovery, `cargo test
--workspace`, `CARGO_ENCODED_RUSTFLAGS="" cargo xtask all`,
`conformance/run.sh`, and the `tests/arm64-build.sh` qualification matrix stay
manual-only. W11 means the full 12-hour qualification per named engine after
candidate freeze, with an exact command, immutable inputs and binary receipts,
run ID, and fixed deadline authorized through
[`bench/native/diagnostics/durable-job.md`](../bench/native/diagnostics/durable-job.md).
Short cycles and check selections do not authorize or qualify W11. These full
workloads are not prerequisites or fallbacks for `runner.py check`.

`python3.14 conformance/image-labels.py --ctrs-binary /path/to/signed/ctrs`
loads tiny disposable image archives and checks populated, empty and absent
labels plus adjacent config fields through an isolated engine socket. It needs
no registry, guest boot or containers; results stay under `.work/tmp`.

For balloon-accounting edits, `cargo test -p ctrs balloon_target_tests` checks
reserve/rounding boundaries. The dependency-free guest parser can be checked
on macOS with `kache "$(command -v rustc)" --test --edition=2021
crates/ctrs-init/src/linux/memory.rs -o .work/tmp/ctrs-memory-tests`, then
`.work/tmp/ctrs-memory-tests` (create `.work/tmp` first). Cross-check the actual
guest component with `CARGO_ENCODED_RUSTFLAGS="" cargo check --offline -p
ctrs-init --target aarch64-unknown-linux-musl`. These select three host-target
and three parser tests, rather than the full suites. The native budget proof
and affected W2/W6 checks are recorded in
[`evidence/native-balloon-2026-11-16.md`](evidence/native-balloon-2026-11-16.md).

On native ARM64 macOS, `conformance/vm-stop.py --ctrs-binary /path/to/signed/ctrs
--portfolio-archive /path/to/portfolio.tar` checks idle sleep, wake, injected VM
loss and recovery, and normal daemon shutdown using an isolated engine. It
checks the pinned common portfolio and saves results under `.work/tmp`.

`conformance/smoke.sh` boots the VM with scratch roots and round-trips a
container. `tests/e2e.sh` runs the Docker CLI end-to-end suite against a
running engine (see its header); `tests/compose.py` and `tests/ecosystem/`
qualify Compose, Testcontainers and Dev Containers, and
[compatibility.md](compatibility.md) says what each one covers. `cargo test --workspace` runs the unit
suite (as root; the `ctrs-init` layers tests need chown to uid/gid 0, so
on unprivileged hosts run them in a root container — CI does this).
`tests/arm64-build.sh --case compatibility` runs the ARM64-on-AMD64
qualification suite in a disposable, isolated environment; `--case
lifecycle` covers concurrent builds, cancellation, worker failure, failed
target execution, daemon restart with cache reuse, and the bundled
emulator's diagnostics (see `docs/evidence/arm64-build.md`).
`bench/arm64-build.sh --verify` runs the short benchmark pilot;
`--samples 5 --all-states` is the full equivalent-work comparison
(envelope: median gap must exceed observed spread on equivalent
successful work before any speed claim; overlapping-load samples are
discarded; the host must be quiet).
`binfmt` handler-free proof is unavailable on hosts where the handlers
are global; the runner fails closed under `--require-no-binfmt`.

### CI critical path

`.github/workflows/ci.yml` runs six jobs at once and a final `evidence` job. The goal is
trigger-to-green under 8 minutes with warm caches; read per-step times from the
Actions jobs API, not the logs.

- `linux-musl` (x86_64 and ARM64) runs `scripts/ci/linux-musl.sh`: it builds the
  canonical builder image with the runner's own Docker (no buildx builder, which
  would export the whole image and load it back) and runs the workspace tests and the
  privileged `ctrs-init` tests in it. `target/` and Cargo's registry and git caches
  persist through one `actions/cache` entry keyed by `Cargo.lock`,
  `rust-toolchain.toml` and the `Dockerfile` (which pins the builder image), so a
  warm run compiles only the workspace crates. A change to any of the three starts
  cold and saves a new entry. The tests themselves take about 30 s; compiling and
  fetching dominated before.
- The ARM64 qualification `cross` case runs as two shards, `cross-amd64` (xtask
  argument parsing and the default AMD64 build) and `cross-arm64` (the ARM64 build,
  the example images and their checks), each on its own runner; `--case cross` still
  runs both halves in one host. The halves were one job of about 330 s, the slowest
  after the musl fix.
- `evidence` (`.github/workflows/scripts/check-ci-evidence.xsh`, XSH on the pinned runtime
  `scripts/ci/xsh-runtime.lock` through `scripts/ci/xsh`, copies of usr's launcher and lock) runs even when a
  job fails or is skipped. It fails unless every job of the workflow succeeded, the
  qualification cases the workflow names are exactly `tests/arm64-build.sh --list`,
  each in one shard, and the musl matrix covers `linux/amd64` and `linux/arm64`.
  Its negative cases are `make test-ci` (`tests/ci/check_ci_evidence_test.xsh`), which the offline harness job
  runs. No branch protection requires `evidence` yet; that is an owner action.
- `cargo xtask linux` runs in a container, and a CI runner starts with no Docker
  volumes, so each build used to fetch the pinned nightly (12 s of rustup) and the `xsh`
  git dependency (42 s) every run: 51 to 55 s from the image pull to the first crate compiled, in
  three runs on `main`. `xtask` now mounts the
  Cargo git directory (both architectures) and, for AMD64, a rustup home that holds the
  pinned nightly (`RUSTUP_HOME=/ctrs-rustup`, its profile set to minimal as the image's
  own home has it). Locally these are Docker volumes beside the registry volume
  (`ctrs-cargo-git-<arch>`, `ctrs-rustup-amd64`). With `CTRS_LINUX_CACHE_DIR` set to an
  absolute directory, each is a subdirectory there instead, and CI persists that
  directory with `actions/cache` keyed by `Cargo.lock`, `rust-toolchain.toml` and
  `xtask/src/main.rs` (which names the images and what is installed in them): the
  exact inputs. `arm64-compat-build` and each `cross` half restore it, then hand it back
  from root. With a cache hit the same span is 1 to 5 s (restoring the entry costs 7 to
  8 s in `arm64-compat-build`, saving it 6 s on a miss); `apk add musl-dev` takes about 1 s
  and is not cached. The compile of the workspace crates (116 to 158 s across runs of the
  same inputs on the hosted runners) is the rest of the chain. Running the cross case's three builds at once on the 4-vCPU runner took
  270 s against about 277 s one after another, so each half keeps them sequential.

## Release qualification

A release is qualified from the artifacts users install, not from a
source build: the signed macOS binary, the musl `ctrs` and `ctrs-init` binaries,
and the guest kernel, initramfs and data-disk template. Docker Engine is
the oracle. `tests/release/qualify_release.py` (`-h` prints its full
reference) fetches a release, checks every asset against `SHA256SUMS` and,
with `--pin`, against the pin `usr` installs from, unpacks it as an
install does, and runs `tests/e2e.sh`, `tests/compat-semantics.sh` and
that suite's `engine` section (containers across an engine restart) on the
release and on Docker Engine, each in a disposable engine with its own data,
state and socket. A check that fails on the release and not on Docker
blocks it; the command exits 1 and names each blocker.

| Cell | Host | Command |
| --- | --- | --- |
| macOS arm64, the VM with the release's guest | Apple silicon | `qualify_release.py macos --release DIR --docker PATH` (reference: Docker Engine in a devbox on the same guest kernel) |
| Linux amd64 | an AMD64 Docker host | `DOCKER_HOST=unix://... qualify_release.py linux --release DIR --arch amd64` |
| Linux arm64 | an ARM64 Docker host | `... linux --release DIR --arch arm64` |
| ARM64 images on AMD64 under emulation | an AMD64 Docker host | `BIN=DIR/x86_64-unknown-linux-musl bash tests/arm64-build.sh --case compatibility` |

`DIR` is what `qualify_release.py fetch --tag release-COMMIT` (or `--pin
~/usr/tools/sync/ctrs.pin.json`) unpacked, by default
`.work/tmp/release/TAG`. The macOS cell runs the stock Docker CLI given by
`--docker` with Compose and buildx from `--plugins`, in a private
`DOCKER_CONFIG`, and with PATH's directories under `HOME` left out, so a
`docker` launcher there cannot stand in for the CLI. A Linux cell puts the
release's daemon and agent in one privileged container and Docker Engine
in another, both from `examples/devbox` with the suites' tools added, on a
Docker Engine that `DOCKER_HOST` names; it refuses a ctrs engine there, so
a test never reaches a live ctrs. Every cell refuses to start below
`--min-free-gib` (default 40) where it writes, and removes what it made
when it ends or is interrupted, unless `--keep`.

The Linux reference runs on the host's own kernel, so kernel effects compare
on a native kernel, within what that kernel has. The suites run inside the
cell's containers, whose root is an overlay, so the cell gives each engine
a loop-backed ext4 disk (32 GiB, sparse, in the container's layer) mounted
over its Docker root (`/var/lib/ctrs` for the candidate, `/var/lib/docker` for
the reference) before the engine starts, switches that loop device to the BFQ
scheduler, and names it to the suite in `CTRS_TEST_DISK`. The device
throttle and blkio checks then act on the disk the containers' writes reach,
the same way on both engines and on any host with a loop driver; the cell
stops with a message when it cannot attach one. `compat-semantics.sh` reads
the blkio weight from `io.weight` (iocost) or, when the kernel has BFQ and no
iocost, from `io.bfq.weight`, where runc and ctrs write it. On threadripper
(`7.2.9-2-stable`, Alpine) `resources` and `update` ran 66 checks with none
skipped (CTRS-81, CTRS-214). Without `CTRS_TEST_DISK` the suite names the
host's root disk, or `/dev/vda` in the VM. The macOS reference
shares the guest kernel and the Mac file transport: e2e's Mac-boundary
checks run against the release alone there, and every e2e failure blocks.
Use disposable engines only: never point a cell at a live engine, its data
root or its socket.

What threadripper's kernel lacks is recorded here and is not worked around
(CTRS-214, 2026-12-18, from `/boot/config-7.2.9-2-stable` and a privileged
container): no `CONFIG_USERFAULTFD` and no `CONFIG_DNOTIFY`, so
`kernel-syscall-userfaultfd` and `kernel-syscall-dnotify` skip in `e2e.sh`
(CRIU-style userfaultfd workloads and dnotify users such as Samba stay
unqualified on this host); and no `CONFIG_BLK_CGROUP_IOCOST`, so there is no
`io.weight` and `kernel-cgroup-io-weight` skips. Its io controller is
otherwise present and delegated: a container's cgroup has `io.max`
(`CONFIG_BLK_DEV_THROTTLING`), `io.latency` and `io.bfq.weight`
(`CONFIG_IOSCHED_BFQ`; its NVMe disk uses the `none` scheduler, so BFQ weights
take effect only on a device switched to it, as the cell does for its loop
disk). Earlier notes called the controller undelegated; it is the iocost file
that is missing. Enabling these options is a change to the host's kernel and
is the owner's.

A check that fails on both engines is listed and does not block, so a
reference failure hides the release's result for that check. The macOS
devbox reference fails 33 semantics checks of its own, among them mount propagation
and recursive read-only binds inside its container, procps `top` output,
xz imports and copies, and pull error statuses.

The suites pull from Docker Hub and public.ecr.aws without credentials.
`tests/compat-semantics.sh` pulls from public.ecr.aws through `pull_retry`
(`tests/lib/pull-retry.sh`), which tries a pull the registry refuses for its
rate limit again after 5, 10, 20, 40 and 60 s (six tries;
`CTRS_TEST_PULL_TRIES` and `CTRS_TEST_PULL_RETRY_SECS` change them), so a
burst of 429 answers no longer ends a suite. Docker Hub serves 100 anonymous pulls an hour to each IPv4 address or IPv6
/64, shared by every engine behind it, and a refused pull ends a suite,
which then counts as not finished and blocks. Give every cell of one
architecture the same `--images FILE`: the first engine pulls the suites'
base images once from `public.ecr.aws/docker/library`, trying a pull that
registry refuses for its rate limit again every 60 s up to 5 times, names
them as Docker Hub does and saves them to FILE, and every engine, candidate and
reference, loads FILE before its suites, so no suite pulls a base image.
The suites' own pull checks still reach Docker Hub, so each cell prints
the anonymous pulls its address has left before the cell, after its suites
and, when a step fails, where it stopped. If a cell needs more than the
budget leaves, the owner chooses between a read-only Docker Hub token
mounted as the cell's `DOCKER_CONFIG` for both engines and a docker.io
pull-through mirror set up the same in both. A loaded image has no
pull source, so the semantics suite's api section pulls `alpine:3.23` once
more before its image identity checks (one Docker Hub pull per engine, or
one through `CTRS_TEST_MIRROR`): the checks then compare a pull's identity
on both engines, not the source Docker's BuildKit records when a build
fetches its base image, which ctrs's builder does not do.
Run a cell when the budget is high and rerun an unfinished suite alone
(`--suite semantics`) once it recovers. The count comes from a `HEAD` of
`registry-1.docker.io/v2/ratelimitpreview/test/manifests/latest` with an
anonymous token, which spends no pull.

`make test-release` runs the script's offline tests: digest refusals, the
oracle comparison, the CLI contract, an interrupted download, the Docker Hub
budget reader on a local stand-in, and the Linux cell's engines, image loading
and budget lines on a fake Docker host.
