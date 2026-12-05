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
curl -fLO "$base/ctrs-aarch64-apple-darwin.zip"
curl -fLO "$base/ctrs-guest-aarch64.tar.gz"
awk '$2 == "ctrs-aarch64-apple-darwin.zip" { host++; print }
     $2 == "ctrs-guest-aarch64.tar.gz" { guest++; print }
     END { if (host != 1 || guest != 1) exit 1 }' SHA256SUMS > install.sha256
shasum -a 256 -c install.sha256
unzip ctrs-aarch64-apple-darwin.zip
mkdir -p "$HOME/.local/bin" "${CTRS_GUEST_DIR:-$HOME/.local/share/ctrs/guest}"
install -m 755 ctrs-aarch64-apple-darwin "$HOME/.local/bin/ctrs"
ln -sf ctrs "$HOME/.local/bin/ctrs-client"
tar -xzf ctrs-guest-aarch64.tar.gz -C "${CTRS_GUEST_DIR:-$HOME/.local/share/ctrs/guest}"
export PATH="$HOME/.local/bin:$PATH"
ctrs engine start
ctrs client run --rm public.ecr.aws/docker/library/alpine:3.22 echo hello
```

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
- Intel Macs: cross-build with `--arch x86_64` (`cargo xtask host --arch
  x86_64`, kernel via `cargo xtask kernel --arch x86_64`); x86-64 is
  smoke-tested only on Intel hardware and is not qualified (N-3).
- Rosetta support (running amd64 containers) is shared into the guest
  automatically when Rosetta is installed. Set `CTRS_ROSETTA=off` before `ctrs engine start`
  to leave it out, so the guest runs no x86-64 binaries, as a Linux host
  without emulation does.
- The engine never creates a docker context. `DOCKER_HOST=unix://…` (or
  `ctrs run …`, which sets it) is the whole integration.
- To run at login, see `docs/launchd.md` for an optional user agent
  (not a LaunchDaemon; ctrs does not need root).

When upgrading, replace both the host binary and guest assets. Existing ext4
data disks expand in place to at least 1 TiB on the next VM boot. Expansion
preserves named volumes and their contents. Allow at least 1 GiB of free host
space before starting an older installation. Insufficient space prevents
expansion before the disk changes; free space and retry. The sparse capacity
does not reserve 1 TiB of host storage. Back up authoritative data before an
upgrade. Host power-loss recovery guarantees remain unqualified.

### When the Mac's disk fills

The VM's data disk is a sparse file, `vm/data.img` in the data root, that
takes space on the Mac only as containers write. The guest stops its writes
2 GiB short of filling the volume that holds the file. Once the Mac's disk has
less free space than that, writes in containers and image pulls fail with
"no space left on device", and the engine's errors say how much the Mac has
free. `docker info` and `ctrs engine status` show a warning, and the engine
log records it. Writes work again within seconds of freeing space on the Mac,
or of removing unused images, containers and volumes.

That limit covers the VM's own new writes. Two cases can still fail a write
the VM has already accepted: a Mac program taking the last free space, and a
container writing into space it preallocated while the Mac's disk is nearly
full (CTRS-235). Ext4 then records an error on the data disk. From the next
boot the engine mounts the disk read-only: containers cannot start or write,
their errors name the next step, and `docker info` and `ctrs engine status`
warn. To return the disk to service:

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

or download the Linux binaries and `SHA256SUMS` from the same release.
Verify their checksums before installing them. The binaries need a host with:

- a kernel with clone3, cgroup v2, overlayfs, and nf_tables/rtnetlink
  (roughly 5.3+; the agent hand-encodes its netlink/nftables messages —
  no external `nft`/`ip` helpers needed);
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
to keep the state where you want it.

To run it as an OpenRC service instead, see [openrc.md](openrc.md).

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
  the host kernel lacks it, rather than reporting it as an engine failure
  (CTRS-214).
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
