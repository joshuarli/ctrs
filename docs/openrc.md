# Optional OpenRC service on a Linux host

On Linux the agent runs as root on the host kernel, so the engine runs as
root and hands the socket to a group. `examples/openrc/ctrs` is an OpenRC
service for Alpine and other OpenRC hosts. It runs `ctrs daemon` with:

| Variable | Default | Effect |
| --- | --- | --- |
| `CTRS_BIN` | `/usr/local/libexec/ctrs/ctrs` | the daemon binary; `ctrs-init` must sit beside it |
| `CTRS_DATA_DIR` | `/var/lib/ctrs/engine` | the daemon's image store and records |
| `CTRS_SOCKET` | `/run/ctrs/docker.sock` | the API socket |
| `CTRS_SOCKET_GROUP` | `ctrs` | group given read and write access to the socket |

Override any of them in `/etc/conf.d/ctrs`. The agent keeps layers,
containers and volumes under `/var/lib/ctrs` whatever `CTRS_DATA_DIR` is,
and sets that directory's mode itself; the default keeps the daemon's tree
in its own subdirectory so the two do not share one.

What is under `/var/lib/ctrs` belongs to the records in one
`CTRS_DATA_DIR`, and an engine with another is refused. If this host ran
`sudo ctrs daemon` before, its records are elsewhere, usually in
`/root/.local/share/ctrs/data`: set `CTRS_DATA_DIR` to that directory in
`/etc/conf.d/ctrs` to go on with them. See
[One data directory on a Linux host](install.md#one-data-directory-on-a-linux-host).

```sh
cargo build --release -p ctrs -p ctrs-init       # on a musl host; elsewhere cargo xtask linux
doas install -d -m 755 /usr/local/libexec/ctrs
doas install -m 755 target/release/ctrs target/release/ctrs-init /usr/local/libexec/ctrs/
doas addgroup -S ctrs && doas addgroup "$USER" ctrs   # log in again for the group
doas install -m 755 examples/openrc/ctrs /etc/init.d/ctrs
doas rc-update add ctrs default
doas rc-service ctrs start
export DOCKER_HOST=unix:///run/ctrs/docker.sock
docker run --rm alpine echo hello
```

Stopping the service sends SIGTERM, the same clean shutdown as for a
foreground daemon, and escalates to SIGKILL after 150 seconds, as long as
`ctrs engine stop` waits: the daemon gives each container its stop
timeout, at most 120 s, before it exits. Set `retry` in
`/etc/conf.d/ctrs` to change it; a shorter window kills the daemon while
containers are still stopping, and they show `Exited (255)` at the next
start. OpenRC also stops every started service that
declares `need ctrs`, and `rc-service ctrs start` does not start them
again; start them yourself. After the daemon exits, the service waits
(up to 60 s) for the engine's agent to finish exiting: the agent stops the
containers after the daemon does, and on a busy disk that exit can sit in
uninterruptible I/O while a container's overlayfs writes back. The next
start would otherwise find the agent's data-root lock still held; the agent
it starts then waits up to two minutes for the lock, and the daemon boots it
once more past its 10 s connect wait. The service wait needs `flock`
(util-linux); without it only the agent's own wait applies.
The daemon log goes to `/var/log/ctrs.log`.

To move a host to a new release, and back, see
[Upgrade and rollback](install.md#upgrade-and-rollback): containers do not
survive a restart of the service, and only their restart policy brings them
back.
