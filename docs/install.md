# Installing ctrs

ctrs is not distributed as an installer; there is no pkg, no Homebrew tap,
no systemd package, and no launchd service by default. You build or copy a
single binary and run it. Everything ctrs writes lives in one private data
root.

## macOS (Apple Silicon)

Build from source:

```sh
cargo xtask host    # target/release/ctrs, ad-hoc signed with com.apple.security.virtualization,
                    # and target/release/ctrs-client -> ctrs
```

or use a locally built `.work/release/ctrs-aarch64-apple-darwin` artifact
from this repository (local builds only — there is no public download yet;
see `docs/evidence/release.md` for its sha256 and entitlements).

Then install the binary, its link and the guest assets, and start the
engine:

```sh
mkdir -p ~/.local/bin ~/.local/share/ctrs/guest
cp target/release/ctrs ~/.local/bin/ctrs       # or any directory on PATH
ln -sf ctrs ~/.local/bin/ctrs-client           # beside ctrs; see "The ctrs-client link"
cp guest/out/Image guest/out/initramfs.cpio ~/.local/share/ctrs/guest/
cp -c guest/out/data.img ~/.local/share/ctrs/guest/   # an APFS clone of the sparse template
export CTRS_GUEST_DIR=~/.local/share/ctrs/guest       # and in your shell profile
ctrs engine start                              # or: ctrs daemon &
ctrs client run --rm public.ecr.aws/docker/library/alpine:3.22 echo hello
```

`ctrs client` is the engine's Docker-compatible client; Compose and buildx
need [their plugins](#installing-the-client-plugins). No Docker CLI is
needed, and any Docker client still works against the engine with
`DOCKER_HOST=unix://$HOME/.local/share/ctrs/run/docker.sock`.

Requirements and notes:

- The binary must be signed with the `com.apple.security.virtualization`
  entitlement — the guest VM will not start without it. `cargo xtask host`
  does this for you (ad-hoc signature). If you re-sign with your own
  identity, keep the entitlement or the engine is useless.
- The guest kernel and initramfs are required assets: build them with
  `cargo xtask kernel`, `cargo xtask guest` (see `docs/development.md`).
  They land in `guest/out/` (gitignored). A `ctrs` run from its checkout
  finds `guest/out` itself; a copy anywhere else reads `CTRS_GUEST_DIR`,
  which must hold `Image`, `initramfs.cpio` and the data disk template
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
upgrade. Host power-loss and full-disk recovery guarantees remain unqualified.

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

or use the locally prepared x86_64/aarch64 Linux artifacts recorded in
`docs/evidence/release.md` (local builds only — there is no public download
yet; see its sha256s). The binaries need a host with:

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

The native Linux path is not yet runtime-qualified (N-1); treat it as a
compile-tested preview. macOS is the qualified platform.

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
