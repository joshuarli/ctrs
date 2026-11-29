# Run the owner-project trial

`trial.py` runs kache's and bctl's own Docker workflows twice, once through
`ctrs client` on a private ctrs engine and once through the Docker CLI
29.10.0 on Docker Engine 29.5.2, and compares the outcomes. Its docstring
states what each cell inherits and what is compared. The recorded results
are in [docs/client-compatibility.md](../../../docs/client-compatibility.md#owner-project-trial).

The commands below run from the checkout root on Apple silicon macOS, with
the owner's checkouts in `~/repos/kache` and `~/repos/bctl`. They write only
under `.work/` and `~/.s/`.

## Start the ctrs engine

1. Build `ctrs`, its `ctrs-client` link and the guest:

   ```sh
   RUSTC_WRAPPER= CARGO_ENCODED_RUSTFLAGS="" cargo xtask host
   RUSTC_WRAPPER= CARGO_ENCODED_RUSTFLAGS="" cargo xtask guest
   ```

2. Give the engine its own data, state, home and guest directory. Copy the
   kernel `Image` and `data.img` from a checkout that has built them
   (`cargo xtask kernel`, `cargo xtask disk`):

   ```sh
   e=$PWD/.work/engine
   mkdir -p $e/data $e/state $e/home $e/guest $e/dockercfg $e/oracle-bin
   cp -c guest/out/initramfs.cpio PATH/TO/guest/out/Image PATH/TO/guest/out/data.img $e/guest/
   ln -sf /opt/homebrew/bin/docker $e/oracle-bin/docker
   ```

3. Start it. Both cells' builds share this VM, so give it 6 CPUs and 8 GiB:

   ```sh
   env CTRS_DATA_DIR=$e/data CTRS_STATE_DIR=$e/state CTRS_SOCKET=$HOME/.s/c5b.sock \
       CTRS_GUEST_DIR=$e/guest CTRS_CPUS=6 CTRS_MEMORY_MIB=8192 HOME=$e/home \
       target/release/ctrs daemon > $e/daemon.out 2>&1 &
   ```

## Start the reference engine

The reference Docker Engine runs in a devbox on the ctrs engine. The devbox
mounts `.work/trial` at the same path, so the kache step's
`-v "$PWD:/kache"` names a directory that exists inside it.

1. Create the devbox with the Docker CLI 29.10.0 and a private
   `DOCKER_CONFIG`, publishing a port for the relay:

   ```sh
   mkdir -p .work/trial
   env PATH=$e/oracle-bin:/usr/bin:/bin:/usr/sbin:/sbin HOME=$e/home DOCKER_CONFIG=$e/dockercfg \
       CTRS_SOCKET=$HOME/.s/c5b.sock DEVBOX_NAME=c5bref \
       examples/devbox/devbox.sh create -v "$PWD/.work/trial:$PWD/.work/trial" -p 127.0.0.1:62375:2375
   ```

2. Relay the devbox's `/var/run/docker.sock` to a Unix socket on the Mac.
   Use Python 3.12 or newer:

   ```sh
   export DOCKER_HOST=unix://$HOME/.s/c5b.sock DOCKER_CONFIG=$e/dockercfg
   /opt/homebrew/bin/docker cp tests/client/relay.py c5bref:/usr/local/bin/relay.py
   /opt/homebrew/bin/docker exec -d c5bref python3 /usr/local/bin/relay.py tcp:0.0.0.0:2375 unix:/var/run/docker.sock
   unset DOCKER_HOST DOCKER_CONFIG
   python3 -I tests/client/relay.py unix:$HOME/.s/c5bref.sock tcp:127.0.0.1:62375 &
   ```

## Run the trial

```sh
TMPDIR=$PWD/.work/tmp python3 -I tests/client/trial/trial.py \
    --ctrs unix://$HOME/.s/c5b.sock --reference unix://$HOME/.s/c5bref.sock
```

A first run on fresh engines took about seven minutes, mostly the kache
image and its Rust build in each cell. It fetches the pinned Compose and
buildx into `.work/trial/plugins`. It clones each project afresh into
`.work/trial/CELL/src`. Then it prints one row per step and every differing
fact below the table. It exits 0 only when every step's facts agree.

- To run one project, add `--project kache` or `--project bctl`.
- To rerun one cell and compare it with the other cell's last results, add
  `--cell ctrs` or `--cell reference`.
- To try another revision of a project, add `--rev kache=REV`.

Raw output for each step is in `.work/trial/results/PROJECT/STEP/CELL/`:
`out`, `err` and `facts.json`.

If you interrupt the trial, the running step gets SIGINT and, 15 seconds
later, SIGKILL. A container that step started keeps running until its
command ends, as it would after `docker run` was killed; its `--rm`
removes it then.

## Stop and clean up

```sh
DOCKER_HOST=unix://$HOME/.s/c5b.sock DOCKER_CONFIG=$e/dockercfg /opt/homebrew/bin/docker rm -f c5bref
kill RELAY_PID ENGINE_PID
rm -rf .work/trial .work/engine
```
