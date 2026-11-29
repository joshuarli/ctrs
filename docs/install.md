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

Then:

```sh
mkdir -p ~/.local/bin
cp target/release/ctrs ~/.local/bin/ctrs   # or any directory on PATH
ln -sf ctrs ~/.local/bin/ctrs-client       # beside ctrs; see "The ctrs-client link"
ctrs daemon &                              # or: ctrs engine start
DOCKER_HOST=unix://$HOME/.local/share/ctrs/run/docker.sock docker run --rm alpine echo hello
```

Requirements and notes:

- The binary must be signed with the `com.apple.security.virtualization`
  entitlement — the guest VM will not start without it. `cargo xtask host`
  does this for you (ad-hoc signature). If you re-sign with your own
  identity, keep the entitlement or the engine is useless.
- The guest kernel and initramfs are required assets: build them with
  `cargo xtask kernel`, `cargo xtask guest` (see `docs/development.md`).
  They land in `guest/out/` (gitignored).
- Intel Macs: cross-build with `--arch x86_64` (`cargo xtask host --arch
  x86_64`, kernel via `cargo xtask kernel --arch x86_64`); x86-64 is
  smoke-tested only on Intel hardware and is not qualified (N-3).
- Rosetta support (running amd64 containers) is shared into the guest
  automatically when Rosetta is installed.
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
as for the Docker CLI. To check an installation, or a fresh `cargo xtask
host` output (`CTRS_BIN=target/release/ctrs`), with the pinned Compose
and buildx in a directory and neither an engine nor Docker needed:

```sh
CTRS_BIN=~/.local/bin/ctrs PLUGINS=/path/to/plugins tests/client/plugins_build.py installed-entrypoint
```

It runs `compose version` as `ctrs client`, as `ctrs-client` by its path
and from `PATH`, with a fresh configuration whose only plugins are the
pinned ones, and fails if any `docker` executable is called.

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

Run it foreground as root:

```sh
sudo ./ctrs daemon
DOCKER_HOST=unix:///root/.local/share/ctrs/run/docker.sock docker run --rm alpine echo hello
```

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
   (or wherever you put them).
3. **Destroy the private state** — this deletes every pulled image,
   container record and the VM disk; back up anything you want first:
   - default install: `rm -rf ~/.local/share/ctrs`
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
