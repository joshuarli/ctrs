# Installing ctrs

ctrs runs without an installer or a default service. The macOS release
contains the signed host binary and the guest assets.

## macOS (Apple Silicon)

Set `tag` to a release tag and run these commands in an empty directory. The
binary and guest archive must come from the same release.

```sh
set -eu
tag=release-REPLACE_WITH_COMMIT
base="https://github.com/joshuarli/ctrs/releases/download/$tag"
curl -fLO "$base/SHA256SUMS"
curl -fLO "$base/ctrs-aarch64-apple-darwin.tar.xz"
curl -fLO "$base/ctrs-guest-aarch64.tar.xz"
awk '$2 == "ctrs-aarch64-apple-darwin.tar.xz" { host++; print }
     $2 == "ctrs-guest-aarch64.tar.xz" { guest++; print }
     END { if (host != 1 || guest != 1) exit 1 }' SHA256SUMS > install.sha256
shasum -a 256 -c install.sha256
tar -xJf ctrs-aarch64-apple-darwin.tar.xz
mkdir -p "$HOME/.local/bin" "${CTRS_GUEST_DIR:-$HOME/.local/share/ctrs/guest}"
install -m 755 ctrs-aarch64-apple-darwin "$HOME/.local/bin/ctrs"
ln -sf ctrs "$HOME/.local/bin/ctrs-client"
tar -xJf ctrs-guest-aarch64.tar.xz -C "${CTRS_GUEST_DIR:-$HOME/.local/share/ctrs/guest}"
export PATH="$HOME/.local/bin:$PATH"
ctrs engine start
ctrs client run --rm public.ecr.aws/docker/library/alpine:3.22 echo hello
```

Each binary archive holds one executable named for its target. Releases
also publish the same binaries as `.zip` archives and the guest as
`ctrs-guest-aarch64.tar.gz`, for installers pinned to them; releases made
before the `.tar.xz` archives publish only those, which `unzip` and
`tar -xzf` unpack.

Add `$HOME/.local/bin` to `PATH`. Outside a checkout, ctrs reads its guest
files from `~/.local/share/ctrs/guest` unless `CTRS_GUEST_DIR` names another
directory. The archive restores the 1 TiB disk template as a sparse file on
APFS. Use a filesystem that supports sparse files and has room for the data
written by the engine.

To build from source, run `cargo xtask host`, `cargo xtask kernel`,
`cargo xtask guest` and `cargo xtask disk`. See [Development](development.md).

`ctrs client` is the engine's Docker-compatible client; Compose and buildx
need [their plugins](#installing-the-client-plugins). No Docker CLI is
needed, and any Docker client still works against the engine with
`DOCKER_HOST=unix://$HOME/.local/share/ctrs/run/docker.sock`.

Requirements and notes:

- The binary must be signed with the `com.apple.security.virtualization`
  entitlement — the guest VM will not start without it. `cargo xtask host`
  does this for you (ad-hoc signature). If you re-sign with your own
  identity, keep the entitlement or the engine is useless.
- The guest kernel, initramfs and disk template are required assets.
  Source builds place them in `guest/out/` (gitignored). A `ctrs` run from its checkout
  finds `guest/out` itself; a copy anywhere else reads `CTRS_GUEST_DIR`, or
  `~/.local/share/ctrs/guest` when it is unset, which must hold `Image`, `initramfs.cpio` and the data disk template
  `data.img`.
- Rosetta support (running amd64 containers) is shared into the guest
  automatically when Rosetta is installed. Set `CTRS_ROSETTA=off` before `ctrs engine start`
  to leave it out, so the guest runs no x86-64 binaries, as a Linux host
  without emulation does.
- The engine never creates a docker context. `DOCKER_HOST=unix://…` (or
  `ctrs run …`, which sets it) is the whole integration.
- To run at login, see `docs/launchd.md` for an optional user agent
  (not a LaunchDaemon; ctrs does not need root).

To upgrade, follow [Upgrade and rollback](#upgrade-and-rollback): replace the
host binary and the guest assets together and restart the engine. Existing
ext4 data disks expand in place to at least 1 TiB on the next VM boot.
Expansion preserves named volumes and their contents. Allow at least 1 GiB
of free host space before starting an older installation. Insufficient
space prevents expansion before the disk changes; free space and retry. The
sparse capacity does not reserve 1 TiB of host storage. Back up
authoritative data before an upgrade. Host power-loss recovery guarantees
remain unqualified.

### When the Mac's disk fills

The VM's data disk is a sparse file, `vm/data.img` in the data root, that
takes space on the Mac only as containers write. The guest stops its writes
2 GiB short of filling the volume that holds the file. Once the Mac's disk has
less free space than that, writes in containers and image pulls fail with
"no space left on device", and the engine's errors say how much the Mac has
free. `docker info` and `ctrs engine status` show a warning, and the engine
log records it. Writes work again within seconds of freeing space on the Mac,
or of removing unused images, containers and volumes.

Space a container preallocates (`fallocate`) takes space on the Mac when it
is preallocated, so it counts against that limit. When another Mac program
takes the last free space faster than the guest notices, the writes the VM
has already accepted wait until there is space again, and then continue. The
guest's console log (`vm-console.log` in the data root) says
`vda: the host failed a write … retrying every 1000 ms` meanwhile. While
the writes wait:

- `docker info` and `ctrs engine status` answer, and their warning says
  the VM's writes wait for space. `docker ps` answers too.
- Containers that write to the data disk stop until you free space on the
  Mac.
- `docker run`, `docker start`, `docker exec`, `docker pull` and
  `docker build` fail at once with "no space left on device" and say why: the
  daemon refuses them while the Mac has 2 GiB or less free, before it asks the
  VM (a build is refused when buildx sends its solve, and an exec when it is
  created or started). Other operations that write through the VM, such as
  `docker load`, `commit` and `cp` into a container, may still wait without
  an error.
- `ctrs engine stop` stops the VM 10 s after asking it to power off, since
  the guest cannot write out what it holds. What containers wrote since
  their last `sync` is lost, as after a power cut. The next boot replays the
  data disk's journal, and files synced before are intact.
- `ctrs engine check-disk` and `repair-disk` refuse until the Mac has more
  than 2 GiB free: e2fsck writes to a copy of the disk.

Should ext4 still record an error on the data disk, from the next boot the
engine mounts the disk read-only: containers cannot start or write, their
errors name the next step, and `docker info` and `ctrs engine status` warn.
To return the disk to service:

1. Free space on the Mac, then run `ctrs engine stop`.
2. Run `ctrs engine check-disk`. It runs e2fsck (`brew install e2fsprogs`)
   on an APFS clone of the disk, so the disk itself is never written. It
   exits 0 when the disk is clean and 1 when it needs repair.
3. Run `ctrs engine repair-disk`. It repairs another clone with
   `e2fsck -f -y`, which may delete damaged files or move them to
   `lost+found`. It puts the clone in place only once it checks clean, and
   keeps the disk it replaces beside it as `vm/data.img.before-repair`.
   Delete that file once containers run as they should.
4. Run `ctrs engine start`.

If e2fsck cannot repair the disk, move `vm/data.img` aside. The engine makes
an empty data disk on its next boot, and images, containers and named volumes
start over.

On Linux, containers' data is a directory of the machine's own filesystem.
When that filesystem fills, writes fail with "no space left on device" and the
error names it; if it goes read-only, `docker info` warns.

### Docker Hub mirrors

Set `CTRS_REGISTRY_MIRRORS` on the daemon to a comma-separated list of
HTTP or HTTPS mirror URLs, for example `http://127.0.0.1:5000`. Alternatively,
set `"registry-mirrors": ["http://127.0.0.1:5000"]` in `vm.json` under
`CTRS_STATE_DIR` (default `~/.local/share/ctrs`). The environment variable
overrides the file. Restart the daemon after changing either setting.
Docker Hub pulls try the mirrors in order and then Docker Hub; pulls from
other registries go directly to those registries. `docker info` shows the
normalized mirror URLs.

### Proxies and a registry's own certificate

Pulls, pushes, `docker login`, `docker search` and `docker import URL` go
through the proxy that is set: on a Linux host the daemon's `HTTPS_PROXY`,
`HTTP_PROXY` and `NO_PROXY` (or their lowercase names), read as Docker reads
them; on a Mac the system's proxy settings, but not a PAC file. `http://`,
`https://` and `socks5://` proxies work, with `user:password@` where the proxy
asks for a login. A registry on this machine is always asked directly.
`docker info` shows the proxies in use.

For a registry whose certificate the system does not trust, put the
authority's certificate at `/etc/docker/certs.d/HOST:PORT/ca.crt`, as for
Docker; a `client.cert` and `client.key` beside it are presented to a registry
that asks for them. On a Mac `~/.docker/certs.d` is read too. The files are
read at each pull and push, so the daemon needs no restart. A certificate that
the registry signed itself works too: `ca.crt` is then a copy of it.

### Registries over plain HTTP

A registry on this machine is asked over plain HTTP, any other over HTTPS with
its certificate checked. To use one elsewhere that speaks plain HTTP, or shows
a certificate that cannot be checked, name it for the daemon: set
`CTRS_INSECURE_REGISTRIES` to a comma-separated list, or
`"insecure-registries": ["nas:5000", "192.168.1.0/24"]` in `vm.json`. The
environment variable overrides the file, and either needs a restart of the
daemon. An entry is `host` or `host:port` as image names write it, or a
network for every registry with an address there. As in Docker, HTTPS is tried
first, without checking the certificate, and plain HTTP where that fails. A
client certificate in `certs.d` is still shown to it.

Anyone on the way to such a registry can read and change what is sent, a
login's password included, so prefer `ca.crt` where the registry can speak
HTTPS. Docker Hub cannot be named. A registry's token server gets the password
over plain HTTP only if it is named too. `docker info` lists what is set.
Builds do not read this setting: pull a base image from such a registry first.

### The ctrs-client link

Docker CLI plugins (Compose, buildx) run their client again through the
executable named in `DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND`, a single
path. `ctrs client` passes them `ctrs-client`, an executable beside `ctrs`
that is `ctrs` itself: started by that name, ctrs is the native client.
Without it, `ctrs client compose …`, `buildx …` and `build` fail and say
how to make it; nothing else needs it.

`cargo xtask host` and `cargo xtask linux` make it as a relative symlink,
`ctrs-client -> ctrs`, beside the binary they build.
Copy only `ctrs` when you install, and make the link again where it goes:
`cp` follows the link and would install a second copy, which the client
refuses because it is not the running executable. A symlink, unlike a
hard link, keeps naming the right file after every rebuild or re-sign
replaces `ctrs`.

Plugins go in `~/.docker/cli-plugins` (or `$DOCKER_CONFIG/cli-plugins`),
as for the Docker CLI; [Installing the client
plugins](#installing-the-client-plugins) gives the commands. To check an
installation, or a fresh `cargo xtask host` output
(`CTRS_BIN=target/release/ctrs`), with the pinned Compose and buildx in a
directory and neither an engine nor Docker needed:

```sh
CTRS_BIN=~/.local/bin/ctrs PLUGINS=/path/to/plugins tests/client/plugins_build.py installed-entrypoint
```

It runs `compose version` as `ctrs client`, as `ctrs-client` by its path
and from `PATH`, with a fresh configuration whose only plugins are the
pinned ones, and fails if any `docker` executable is called.

## Installing the client plugins

`ctrs client build`, `buildx`, `bake` and `compose` run the upstream
Compose and buildx plugins, as the Docker CLI does. Install the pinned
release binaries from their GitHub releases into `~/.docker/cli-plugins`
(`$DOCKER_CONFIG/cli-plugins` when `DOCKER_CONFIG` is set), where
`ctrs client` and the plugins find each other. Nothing else is needed: no
Docker CLI, Docker Desktop or Docker Engine.

macOS (Apple Silicon):

```sh
mkdir -p ~/.docker/cli-plugins && cd ~/.docker/cli-plugins
curl -fLo docker-compose https://github.com/docker/compose/releases/download/v5.5.0/docker-compose-darwin-aarch64
curl -fLo docker-buildx https://github.com/docker/buildx/releases/download/v0.39.0/buildx-v0.39.0.darwin-arm64
cat > SHA256SUMS <<'EOF'
6777710e5a5db5709e5f4b5985844e74b73cc1a6123e3a6690b6ababf2deaf51  docker-compose
0190e4b9c85510974290f9a597e86c4d8200be782aeaa3df7d756ab4423d6b2d  docker-buildx
EOF
sha256sum -c SHA256SUMS && rm SHA256SUMS
chmod +x docker-compose docker-buildx
```

Linux (arm64):

```sh
mkdir -p ~/.docker/cli-plugins && cd ~/.docker/cli-plugins
curl -fLo docker-compose https://github.com/docker/compose/releases/download/v5.5.0/docker-compose-linux-aarch64
curl -fLo docker-buildx https://github.com/docker/buildx/releases/download/v0.39.0/buildx-v0.39.0.linux-arm64
cat > SHA256SUMS <<'EOF'
ff42489f5a9b879d5d117c5ffea6defc27390b3286da8ad52cbc9c6ab5df590e  docker-compose
722cdcdfdd6f3fb943fa1ba75102d057feb18ba72aab93b1b0a8cf2b2b48a25f  docker-buildx
EOF
sha256sum -c SHA256SUMS && rm SHA256SUMS
chmod +x docker-compose docker-buildx
```

The digests are Compose's `checksums.txt` entries and the buildx release
assets' digests (buildx's `checksums.txt` lists no macOS binaries);
`tests/client/plugins_build.py` pins the same. For all users of a Linux
host, `/usr/local/lib/docker/cli-plugins` works too. On x86-64 Linux the
assets are `docker-compose-linux-x86_64` and `buildx-v0.39.0.linux-amd64`,
checked against the same release's checksums; that platform is not
qualified. A credential helper (`docker-credential-NAME`, named by
`credsStore` or `credHelpers` in `config.json`) is found on `PATH`, as the
Docker CLI finds it; none is required.

`tests/client/clean_install.py` qualifies this path: it installs `ctrs`,
its link and these plugins into a fresh, empty home with these steps, then
runs a workflow through `ctrs client` alone with no Docker executable
reachable ([results](client-compatibility.md#clean-install)):

```sh
CTRS_BIN=target/release/ctrs ENGINE=unix://$HOME/.local/share/ctrs/run/docker.sock tests/client/clean_install.py
```

## Linux

No systemd requirement. The static binaries are built in a container:

```sh
cargo xtask linux            # host arch (arm64 on Apple Silicon): target/linux/release/{ctrs,ctrs-init}
                             # and target/linux/release/ctrs-client -> ctrs
cargo xtask linux --arch amd64   # target/linux-x86_64/release, with the same link
cargo xtask linux --arch arm64   # cross-compiled on the build platform (Linux hosts)
```

or download the Linux archives (`ctrs-TRIPLE.tar.xz` and
`ctrs-init-TRIPLE.tar.xz`) and `SHA256SUMS` from the same release.
Verify their checksums before installing them. The binaries need a host with:

- a kernel with clone3, cgroup v2, overlayfs, and nf_tables/rtnetlink
  (roughly 5.3+; the agent hand-encodes its netlink/nftables messages —
  no external `nft`/`ip` helpers needed). Before 5.11 a container's
  programs also get the descriptors that the agent was started with;
- root, or a delegated cgroup v2 subtree plus `CAP_SYS_ADMIN`-class
  capabilities — the agent runs as root on the host kernel and owns the
  container namespaces; nothing sandboxed is supported;
- `iptables`/`nftables`-class networking handled by the agent's own
  netlink code — no external nft/`ip` helpers are needed;
- musl static binaries: copy `ctrs` and `ctrs-init` onto the host and
  make the `ctrs-client` link beside `ctrs` (`ln -s ctrs ctrs-client`,
  see [the ctrs-client link](#the-ctrs-client-link)); no package
  installation at runtime.

Run it foreground as root, and the client in another shell:

```sh
sudo -H ./ctrs daemon
sudo -H ./ctrs client run --rm public.ecr.aws/docker/library/alpine:3.22 echo hello
```

Install [the client plugins](#installing-the-client-plugins) for the user
that runs `ctrs client`.

When the engine runs as root its data root resolves against root's home
(`/root/.local/share/ctrs`); set `CTRS_DATA_DIR`/`CTRS_SOCKET` explicitly
to keep the state where you want it, and the same every time.

To run it as an OpenRC service instead, see [openrc.md](openrc.md), and
first [One data directory on a Linux host](#one-data-directory-on-a-linux-host).

A Linux host is runtime-qualified (N-1 closed; the run is recorded in
[decisions.md](decisions.md) and summarized below). One x86-64 Alpine host
(kernel 7.2, 32 cores) ran the engine as root under
[the OpenRC service](openrc.md) with the socket owned by group `ctrs`, and
from a second shell, through the Docker CLI against that socket:

| Suite | Result |
| --- | --- |
| `cargo test --workspace` (musl, native, as root) | 677 passed, 0 failed |
| `tests/e2e.sh` (Docker CLI 29.9, Compose 5.5.0, buildx 0.39.0) | 529 passed, 0 failed, 31 skipped |
| `tests/compat-semantics.sh` | 965 passed, 0 failed, 9 skipped |
| `tests/linux-host.sh` | 28 passed, 0 failed |

The skips are the macOS-only cases (the VM's host-side relays, its loopback
netstat, the host DNS relay and `--pid host` host loopback) plus, on a Linux
host, the kernel-feature and tool checks the host itself cannot satisfy,
each skipped with the host fact named.

What differs from macOS, and what that means:

- The engine runs containers on the host's own kernel, so a kernel feature
  the host lacks (userfaultfd, `fcntl(F_NOTIFY)`, the io controller) is
  missing in containers there too: `tests/e2e.sh` skips such a check when
  the host kernel lacks it, rather than reporting it as an engine failure.
  [Development](development.md#release-qualification) records what
  threadripper's kernel lacks.
- Published ports are forwarded by the kernel (nf_tables DNAT) for every
  address but loopback, and the daemon relays the host's own loopback
  connections in user space; a container reaching a published port sees
  the server's bridge gateway, as Docker's userland proxy shows.
- There is no guest to boot: `ctrs-init` runs beside the daemon as the
  agent. Bind-mount changes reach containers through the host kernel's own
  inotify, so the agent relays no change events.
- Added capabilities are effective for the container's first process only
  when it runs as root: a non-root user with `--cap-add NET_BIND_SERVICE`
  still cannot bind a port below 1024, as with Docker (run as root, give the
  binary file capabilities, or lower the host's
  `net.ipv4.ip_unprivileged_port_start`).
- A restart of the service waits for the engine's agent to exit, which can
  take tens of seconds on a busy disk ([openrc.md](openrc.md)). Should the
  next start still meet that agent's data-root lock (it can sit in
  uninterruptible I/O, where no signal reaches it), the agent started then
  waits for the lock, saying so on the console every 5 s for up to two
  minutes, instead of exiting, and the daemon boots the agent once more past
  its 10 s connect wait, so the first request after a restart does not fail.
  A data root held by a live engine is still refused.

### One data directory on a Linux host

On Linux the containers, unpacked layers and volumes are always under
`/var/lib/ctrs`. `CTRS_DATA_DIR` moves only the engine's records and images.
What is under `/var/lib/ctrs` belongs to the first engine that starts there,
which `/var/lib/ctrs/owner` names, and an engine with other records is
refused before it changes anything. Its error names both directories. It
comes up most when an engine that ran as `sudo ctrs daemon`, with its
records in `/root/.local/share/ctrs/data` or in your own home, is started as
[the OpenRC service](openrc.md), whose records are in
`/var/lib/ctrs/engine`.

- To go on with the first engine's data, start with its data directory:
  `CTRS_DATA_DIR=/root/.local/share/ctrs/data`, in `/etc/conf.d/ctrs` for the
  service.
- A data directory you moved keeps its data: it is known by the id in its
  `engine.id`. A copy of one that is still there is refused.
- A data directory restored from a backup older than its `engine.id`, or
  made again in the same place, is not known. If the data does belong to it,
  hand it over, with the engine stopped and the path of the data directory
  alone:

  ```sh
  echo /root/.local/share/ctrs/data | sudo tee /var/lib/ctrs/owner
  ```

  Nothing is deleted then, not even containers and layers that the records
  do not have. The engine frees no unpacked layers for as long as the file
  stays so. Remove the file and restart the engine to give it the data as
  its own, which deletes the containers and layers it has no record of.
- To run a second engine, for a test say, run it in a privileged container
  or a VM with a `/var/lib/ctrs` of its own.

Data from a release before this check has no owner. The first engine that
starts after the upgrade becomes the owner and deletes the containers and
layers it has no record of, as every start did, unless the data looks like
another engine's. Then it is refused too, every time, until you hand the data
over as above. An engine that has a record of one of the containers there is
taken as their owner.

- The engine never ran with its data directory. This is the usual move from
  `sudo ctrs daemon` to the service. It also happens when a data directory was
  deleted: hand the data over to keep it, or,
  if you want none of it, stop the engine and delete `/var/lib/ctrs/containers`,
  `/var/lib/ctrs/layers` and `/var/lib/ctrs/volumes`.
- Its records have containers that ran, but none of the containers there. This
  is a data directory you used before the current one. An engine whose
  containers another one deleted before can also be refused, if a crash since
  then left only `--rm` containers there: hand the data over.

`release-776ae9e5` keeps an owner but does not look for these signs. The first
engine that starts with it takes data without an owner, so on a host with two
data directories start the one whose containers you keep first.

One case is not noticed: a data directory that was used before, and has no
record of a container that ran. An engine that only ran `--rm` containers when
the machine lost power looks the same, so it is not refused. On a host that
had engines with two data directories, start the one whose containers you keep
first.

A release from before the check does not look at the owner, so after a
rollback the old behavior is back.

## Upgrade and rollback

An upgrade installs the host binary, the agent and, on macOS, the guest
assets from one release, then restarts the engine. Qualify the release
first ([release qualification](development.md#release-qualification)).

### What a restart does to containers

ctrs has no live restore, on either platform. Its containers stop when the
engine stops and start again only through their restart policy, as with
Docker Engine without `live-restore`:

- **Stop.** `ctrs engine stop`, SIGTERM to the daemon, and `rc-service ctrs
  stop` all run the same shutdown. It sends every running container its stop
  signal, waits its stop timeout (10 s unless the container sets another;
  all containers in parallel, at most 120 s), then kills what is left.
  Container records, images, volumes and networks stay.
- **Start.** The engine restarts the containers whose policy asks for it:
  `always`, `unless-stopped` unless a user stopped the container, and
  `on-failure` after a nonzero exit while retries remain. A `--rm`
  container or one that never started does not restart. Every other
  container stays exited, with its record and its writable layer.
- **Crash.** When the daemon dies without that shutdown, on Linux the
  agent kills the containers as soon as its daemon is gone and removes
  their cgroups and network; on macOS the VM ends with the daemon. At the
  next start the containers that were running show `Exited (255)`, and
  the restart policies above apply.
- **macOS.** The VM is the daemon's child, and it also stops on its own
  after `CTRS_IDLE_SECS` (60 s) with nothing running. Every boot reads
  `Image` and `initramfs.cpio` from the guest directory again and keeps
  the active data disk, `$CTRS_DATA_DIR/vm/data.img` (default
  `~/.local/share/ctrs/data/vm/data.img`), so images, containers and
  volumes survive an upgrade; the release's `data.img` is only the template
  for a new data root.
- **Service managers.** A service manager must let the daemon finish that
  shutdown: `ctrs engine stop` waits 150 s for it, and the examples give
  the same window before SIGKILL (OpenRC `retry`, systemd
  `TimeoutStopSec`, launchd `ExitTimeOut`; see [openrc.md](openrc.md)
  and [launchd.md](launchd.md)). A daemon killed sooner takes the crash
  path above: the containers still stopping show `Exited (255)` at the
  next start. An OpenRC service installed before this window was set
  sends SIGKILL after 30 s; replace `/etc/init.d/ctrs` with
  `examples/openrc/ctrs`.
- **OpenRC.** After the daemon exits, the service waits up to 60 s for
  the agent to release its lock. Stopping ctrs also
  stops every started service that declares `need ctrs`, and starting
  ctrs does not start them again ([openrc.md](openrc.md)).

`compat-semantics.sh engine` checks this behaviour against Docker in every
release cell. Containers without a restart policy, and any started with
`--rm`, do not come back: recreate them after the upgrade, or give them
`--restart unless-stopped` before it. Builds in progress fail when their
BuildKit builder stops with the rest; run them again after the start.

The daemon and the agent must come from the same release. Each speaks one
wire protocol. A daemon works with an agent of its own protocol or an older
one it still supports (`MIN_AGENT_PROTOCOL`, 12), and refuses any other (`the VM agent speaks protocol X, this ctrs
speaks Y`). Any mixed pair, including one that the daemon accepts, is
unqualified. `usr` sync and the Alpine
provisioner replace the installed files in place and do not restart the
engine: until it restarts, the old daemon keeps running, and on macOS its
next VM boot starts the new guest under it. Stop the engine before
installing, or restart it at once after.

### Before you start

1. Check free space. Upgrading itself writes about 50 MB, but a data disk
   from an older release grows to 1 TiB of sparse capacity at its first
   boot, which needs at least 1 GiB free, and the guest's writes wait if
   the host volume fills while it writes (CTRS-233, CTRS-237). Do not upgrade, or
   start the engine, with the volume nearly full:

   ```sh
   df -h "$HOME"                          # macOS
   df -h /var/lib/ctrs /usr/local/libexec # Linux
   ```

2. Record what runs and how each container restarts:

   ```sh
   docker ps --format '{{.Names}}\t{{.Status}}' > ctrs-before.txt
   docker inspect --format '{{.Name}} restart={{.HostConfig.RestartPolicy.Name}} rm={{.HostConfig.AutoRemove}} stop-timeout={{.Config.StopTimeout}}' $(docker ps -q)
   ```

### macOS, installed by usr sync

`sh sync tools ctrs` installs the release pinned in
`~/usr/tools/sync/ctrs.pin.json` (or the pin `USR_CTRS_RELEASE_PIN`
names) into `~/.local/bin` and the guest directory. Keep the current
files for a rollback first; APFS clones take no space:

```sh
bin=$HOME/.local/bin/ctrs
guest=${CTRS_GUEST_DIR:-$HOME/.local/share/ctrs/guest}
prev=$HOME/.local/share/ctrs/previous
mkdir -p "$prev"
cp -c "$bin" "$guest/Image" "$guest/initramfs.cpio" "$guest/data.img" "$prev/"
ctrs --version > "$prev/version"
```

Copy the pin that installed the current release to `$prev/ctrs.pin.json`
as well, before you update `~/usr`. Then:

```sh
ctrs engine stop                # returns when the daemon has exited (at most 150 s)
sh sync tools ctrs              # verifies every digest and the signature
ctrs engine start
ctrs --version                  # the new build
docker info --format '{{.KernelVersion}}'      # the release's guest kernel
docker ps --format '{{.Names}}\t{{.Status}}'   # compare with ctrs-before.txt
docker run --rm --pull always public.ecr.aws/docker/library/alpine:3.22 true
```

`docker info` answering means the new VM booted and its agent speaks the
daemon's protocol. The smoke run pulls its multi-platform image afresh, so
it runs the host's architecture: a local tag can hold another
architecture's image (one host's `alpine:latest` was linux/arm64 on an
AMD64 host) and fail with `exec format error` on a healthy engine. If a step fails, roll back:

```sh
ctrs engine stop
mv -f "$prev/ctrs" "$bin"
mv -f "$prev/Image" "$prev/initramfs.cpio" "$prev/data.img" "$guest/"
ctrs engine start
```

A later `sh sync tools ctrs` installs the pinned release again; to keep the
rollback, run it with `USR_CTRS_RELEASE_PIN=$prev/ctrs.pin.json` or revert
the pin in `~/usr`. Remove `$prev` once the new release has proved itself.

### Linux, under OpenRC

The service runs `/usr/local/libexec/ctrs/ctrs` with `ctrs-init` beside it;
the agent keeps its data in `/var/lib/ctrs`, the daemon in
`/var/lib/ctrs/engine`, and the socket is `/run/ctrs/docker.sock`. On a host
the Alpine provisioner set up, `/usr/local/libexec/ctrs/release` names the
installed release.

1. Keep the current binaries:

   ```sh
   cat /usr/local/libexec/ctrs/release; /usr/local/libexec/ctrs/ctrs --version
   doas cp -a /usr/local/libexec/ctrs /usr/local/libexec/ctrs.previous
   ```

2. Record the services that need ctrs. OpenRC stops every started one with
   ctrs, and starting ctrs does not start them again:

   ```sh
   for f in $(grep -l 'need .*ctrs' /etc/init.d/*); do printf '%s: ' "${f##*/}"; rc-service "${f##*/}" status; done
   ```

3. Stop the engine. This returns after the daemon has exited and the agent
   has released its lock:

   ```sh
   doas rc-service ctrs stop
   ```

4. Install the new release. On a provisioned host, update the pin in
   `~/usr` and apply; the provisioner verifies the digests, replaces the
   files and starts the service:

   ```sh
   doas sh usr/bootstrap/buildlib-run -- -P -s usr/host/alpine/provision.py apply server
   ```

   By hand, fetch and verify the release
   (`tests/release/qualify_release.py fetch --pin PIN --target
   x86_64-unknown-linux-musl` does both, from the pin you will put in
   `~/usr`, into `DIR`, by default `.work/tmp/release/TAG` of the ctrs
   checkout), install both binaries together and start the service:

   ```sh
   doas install -m 755 DIR/x86_64-unknown-linux-musl/ctrs DIR/x86_64-unknown-linux-musl/ctrs-init /usr/local/libexec/ctrs/
   doas rc-service ctrs start
   ```

   Then write the `release` record the provisioner compares with its pin,
   `TAG:TRIPLE:ARCHIVE=SHA256,ARCHIVE=SHA256` for the engine and agent
   archives, so that its next run takes the hand install as current rather
   than reinstalling:

   ```sh
   t=x86_64-unknown-linux-musl
   jaq -r --arg t "$t" '"\(.tag):\($t):\(.targets[$t].binary.archive)=\(.targets[$t].binary.sha256),\(.targets[$t].init.archive)=\(.targets[$t].init.sha256)"' PIN |
     doas tee /usr/local/libexec/ctrs/release >/dev/null
   ```

5. Start the services step 2 found started, then verify:

   ```sh
   doas rc-service NAME start      # each of them
   /usr/local/libexec/ctrs/ctrs --version
   docker info > /dev/null && echo the engine answers
   docker ps --format '{{.Names}}\t{{.Status}}'   # compare with ctrs-before.txt
   docker run --rm --pull always public.ecr.aws/docker/library/alpine:3.22 true
   doas tail -n 50 /var/log/ctrs.log
   ```

To roll back, stop the service, put the previous binaries and record back,
start it and the services that need it, then revert the pin in `~/usr` so
the provisioner does not reinstall the new release:

```sh
doas rc-service ctrs stop
doas cp -a /usr/local/libexec/ctrs.previous/. /usr/local/libexec/ctrs/
doas rc-service ctrs start
doas rc-service NAME start      # each service from step 2
```

Remove `/usr/local/libexec/ctrs.previous` once the new release has proved
itself. On-disk records and the data disk need no conversion in either
direction; the wire protocol only ties the daemon to its agent.

## Uninstall

There is nothing to revert: ctrs installs no system files, no services, no
docker contexts, and no shell configuration. To remove it:

1. Stop the engine: `ctrs engine stop` (or `kill` the daemon; the VM exits
   with it).
2. Remove the binary and its link: `rm ~/.local/bin/ctrs ~/.local/bin/ctrs-client`
   (or wherever you put them), and the plugins if nothing else uses them:
   `rm ~/.docker/cli-plugins/docker-compose ~/.docker/cli-plugins/docker-buildx`.
3. **Destroy the private state** — this deletes every pulled image,
   container record and the VM disk; back up anything you want first:
   - default install: `rm -rf ~/.local/share/ctrs` (the guest assets too,
     when they are in `~/.local/share/ctrs/guest`)
   - with `CTRS_DATA_DIR` set: also `rm -rf "$CTRS_DATA_DIR"` (image store,
      VM data, data-root `.lock`)
   - on a Linux host: also `rm -rf /var/lib/ctrs` as root (containers,
     layers and volumes); while it stays, an engine with a new data
     directory is refused
   - with `CTRS_STATE_DIR` set: also remove that directory (vm.json, logs)
   - the daemon's own state directory is always `$HOME/.local/share/ctrs`
     (e.g. `builder.json`) even when the other two are redirected — remove
     it too; uninstalling with only a custom `CTRS_DATA_DIR` leaves it behind
4. If you installed the optional launchd example, remove it:
   `launchctl bootout gui/$UID ~/Library/LaunchAgents/<file>.plist` and
   `rm ~/Library/LaunchAgents/<file>.plist`.
5. If you built guest assets in the repo, `guest/out/` is disposable
   (`git clean`); `.work/` is scratch.

Nothing else exists to clean up: no `/etc/resolver` entries, no
`/var/run/docker.sock`, no group memberships (unlike the
`docker`-group model).

The uninstall steps were verified on a scratch install: a throwaway
`CTRS_DATA_DIR` with a container run, the binary, the data root and the
state directory under the scratch `HOME` removed — the scratch tree was
left with no private state, and the real `~/.local/share/ctrs` was
untouched (and did not exist before the check).
