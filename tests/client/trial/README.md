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

## Run it on arm64 Linux

On Linux the ctrs cell must run where no Docker program or socket exists,
so each cell runs on its own Linux host: the Linux `ctrs` as root in a
privileged `alpine:3.22` container, and the reference in a devbox. Both
are containers on the macOS ctrs engine above, so they share the ctrs
guest kernel and run natively on arm64.

1. Build the Linux `ctrs`, `ctrs-init` and `ctrs-client` link through that
   engine, and fetch the Docker CLI 29.10.0 for Linux. Its `--version`
   must name the build `fdd4b8e`, the commit of the Homebrew CLI:

   ```sh
   env PATH="$e/oracle-bin:$PATH" DOCKER_HOST=unix://$HOME/.s/c5b.sock DOCKER_CONFIG=$e/dockercfg \
       RUSTC_WRAPPER= CARGO_ENCODED_RUSTFLAGS="" cargo xtask linux
   mkdir -p .work/dl && curl -fsSL https://download.docker.com/linux/static/stable/aarch64/docker-29.10.0.tgz \
       | tar -xzf - -C .work/dl docker/docker
   ```

2. Make a source for each project under `.work/`, for example a
   depth-1 repository of kache's pinned commit from a local clone:

   ```sh
   git clone --local --no-checkout ~/repos/kache .work/sources/kache-full
   git init -q .work/sources/kache && git -C .work/sources/kache fetch -q --depth 1 \
       --upload-pack 'git -c uploadpack.allowAnySHA1InWant=true upload-pack' "$PWD/.work/sources/kache-full" REV
   git -C .work/sources/kache update-ref refs/heads/main REV
   ```

3. With `DOCKER_HOST` and `DOCKER_CONFIG` naming the macOS engine as
   above, start the Linux engine in a container with its data on volumes,
   and copy the harness, the binaries and the source in. `ctrs engine
   start` leaves the daemon to PID 1, so PID 1 must reap it, as a host's
   init does: `tini`, a name the Docker check does not match. `docker cp`
   keeps the Mac's owner, which git refuses as root, hence the `chown`:

   ```sh
   docker run -d --name c5blx --privileged --tmpfs /run -v c5blx-state:/var/lib/ctrs \
       -v c5blx-data:/data -v c5blx-trial:/trial -e CTRS_DATA_DIR=/data --entrypoint /bin/sh alpine:3.22 \
       -c 'apk add -q python3 git curl tini && exec tini -s -- tail -f /dev/null'
   docker exec c5blx mkdir -p /opt/ctrs /trial/harness /trial/sources /trial/tmp
   docker cp target/linux/release/ctrs c5blx:/opt/ctrs/ctrs
   docker cp target/linux/release/ctrs-init c5blx:/opt/ctrs/ctrs-init
   docker exec c5blx ln -s ctrs /opt/ctrs/ctrs-client
   docker cp tests c5blx:/trial/harness/ && docker cp .work/sources/kache c5blx:/trial/sources/kache
   docker exec c5blx sh -c 'chown -R 0:0 /trial && /opt/ctrs/ctrs engine start'
   ```

4. Start the reference devbox the same way, from the devbox image, with
   its Docker Engine started through `exec` so that it can be stopped and
   started again inside the running devbox, and the Linux Docker CLI
   outside its volumes:

   ```sh
   docker build --build-arg DEVBOX_PACKAGES=curl -t ctrs-devbox-c5blxref:1 examples/devbox
   docker run -d --name c5blxref --privileged --stop-timeout 60 -v c5blxref-docker:/var/lib/docker \
       -v c5blxref-work:/work --entrypoint /sbin/tini-static ctrs-devbox-c5blxref:1 -- tail -f /dev/null
   docker exec -d c5blxref sh -c 'exec /usr/local/sbin/devbox-init --bip 10.250.0.1/16 \
       --default-address-pool base=10.251.0.0/16,size=24 > /var/log/dockerd.log 2>&1'
   docker exec c5blxref mkdir -p /opt/oracle /work/c5b/harness /work/c5b/sources /work/c5b/tmp
   docker cp .work/dl/docker/docker c5blxref:/opt/oracle/docker
   docker cp tests c5blxref:/work/c5b/harness/ && docker cp .work/sources/kache c5blxref:/work/c5b/sources/kache
   docker exec c5blxref chown -R 0:0 /work/c5b
   ```

5. Run the reference cell, copy its results into the Linux ctrs host, and
   run the ctrs cell there, which prints the comparison:

   ```sh
   docker exec -e TMPDIR=/work/c5b/tmp c5blxref python3 -I /work/c5b/harness/tests/client/trial/trial.py \
       --cell reference --reference unix:///var/run/docker.sock --docker /opt/oracle/docker \
       --work /work/c5b/trial --sources /work/c5b/sources --project kache
   docker cp c5blxref:/work/c5b/trial/results .work/tmp/ && docker exec c5blx mkdir -p /trial/trial
   docker cp .work/tmp/results c5blx:/trial/trial/ && docker exec c5blx chown -R 0:0 /trial/trial
   docker exec -e TMPDIR=/trial/tmp c5blx python3 -I /trial/harness/tests/client/trial/trial.py \
       --cell ctrs --ctrs unix:///root/.local/share/ctrs/run/docker.sock --client /opt/ctrs/ctrs \
       --work /trial/trial --sources /trial/sources --project kache
   ```

## Run the lifecycle trial

`--project lifecycle` needs no checkout. Its engine steps run each
cell's `--engine-control` command with `stop`, `start` or `restart` as
`$1`. Its `image` step compares every name of the image it pulls, so
neither engine may hold other names for ECR Public's `alpine:3.22`, such
as the four-cell runner's fixture tags. Docker's own messages do not depend on the client's platform once
paths are normalized, so one reference run in the Linux devbox serves
both ctrs cells.

1. In the Linux devbox, `dockerd-control` stops its Docker Engine with
   SIGTERM and waits for it to exit, or starts it again with
   `devbox-init` and the options above. Copy it in and run the reference
   cell:

   ```sh
   docker cp tests/client/trial/dockerd-control c5blxref:/opt/oracle/dockerd-control
   docker exec -e TMPDIR=/work/c5b/tmp c5blxref python3 -I /work/c5b/harness/tests/client/trial/trial.py \
       --cell reference --reference unix:///var/run/docker.sock --docker /opt/oracle/docker \
       --work /work/c5b/lc --project lifecycle --engine-control 'reference=/opt/oracle/dockerd-control "$1"'
   docker cp c5blxref:/work/c5b/lc/results .work/tmp/lc/
   ```

2. Linux ctrs, after copying those results into `c5blx:/trial/lc/results`:

   ```sh
   docker exec -e TMPDIR=/trial/tmp c5blx python3 -I /trial/harness/tests/client/trial/trial.py \
       --cell ctrs --ctrs unix:///root/.local/share/ctrs/run/docker.sock --client /opt/ctrs/ctrs \
       --work /trial/lc --project lifecycle --engine-control 'ctrs=/opt/ctrs/ctrs engine "$1"'
   ```

3. macOS ctrs, on an engine of its own, since restarting the engine that
   hosts the devbox and `c5blx` would stop them too. A script that runs
   `ctrs engine "$1"` with that engine's `CTRS_DATA_DIR`, `CTRS_STATE_DIR`,
   `CTRS_SOCKET`, `CTRS_GUEST_DIR` and `HOME` starts it and controls it:

   ```sh
   mkdir -p .work/lc && cp -R .work/tmp/lc/results .work/lc/
   LC_CONTROL start
   TMPDIR=$PWD/.work/tmp python3 -I tests/client/trial/trial.py --cell ctrs \
       --ctrs unix://$HOME/.s/c5blc.sock --work .work/lc --project lifecycle --engine-control "ctrs=LC_CONTROL \"\$1\""
   ```

## Stop and clean up

```sh
DOCKER_HOST=unix://$HOME/.s/c5b.sock DOCKER_CONFIG=$e/dockercfg /opt/homebrew/bin/docker rm -f c5bref c5blx c5blxref
LC_CONTROL stop
kill RELAY_PID ENGINE_PID
rm -rf .work/trial .work/lc .work/engine .work/sources .work/dl
```
