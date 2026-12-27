# Docker compatibility contract

What a stock Docker client gets from ctrs today, operation by operation and,
where behavior changes, field by field. Each status comes from the source
and, where one exists, a test or reproduction that checks the effect, never
from a routed endpoint or a count of passing checks. This is the table the
[Docker replacement compatibility](roadmap.md#campaign-docker-replacement-compatibility)
campaign closes; [README](../README.md) claims nothing beyond it.

| Status | Meaning |
| --- | --- |
| **verified** | A cited test checks the effect, and it passed on ctrs in the recorded run (or at the revision the row names). |
| **unqualified** | Implemented-but-unqualified: source applies it, but no test checks the effect. |
| **refused** | Unsupported: the request fails with an error. Still a missing feature. |
| **wrong** | Accepted with wrong behavior: success is returned, but the effect differs from the reference or is absent. |

The status shown is the one at the recorded revision. Kubernetes is excluded.

## Recorded run

| Identity | Value |
| --- | --- |
| ctrs | At `5ba45f5` (wire protocol 12), e2e with Compose v5.5.0: 560 passed, 0 failed, 0 skipped; an earlier run passed 558, failed 0 and skipped 2 because `CTRS_DATA_DIR` was unset. On a fresh private engine at `5ba45f5`, buildx default passed 180/180 and container 138/138; compat-semantics passed 972, failed 1 and skipped 3: `mirror-blob` failed because the suite had already pulled the same image for registry setup, and `import-xz`, `import-xz-cut` and `import-zstd` skipped because the tools were absent from PATH. Latest recorded Compose and Dev Containers runs: `785ca09`. e2e, buildx and `tests/compat-semantics.sh` runs: D24 lane head `b082f5d` (wire protocol 11) with the 2026-11-28 iocost `Image`: e2e 560/560 with Compose v5.5.0, buildx default 180/180, container 138/138, compat-semantics 854/855 on ctrs, the one miss a public.ecr.aws 429 that passes on rerun. The reference's last full compat-semantics run, at the D19 head, was 762/764 from the Mac; its two misses read host paths through the devbox share, and those sections pass 103/103 with the devbox's own CLI. The initial Compose/ecosystem/e2e run was at `8354088`; that initial Compose run used a guest kernel built 2026-11-16, which predates `guest/kernel/patches/0006`–`0017`. Suite-specific identities are listed below. |
| ctrs engine | Private data root, 6 CPUs, 6144 MiB; API 1.54 (1.40 minimum) |
| Reference engine | Docker Engine 29.5.2 (Alpine 3.23 `docker-engine-29.5.2-r0`, containerd 2.2.0, runc 1.4.4), containerd image store (`io.containerd.snapshotter.v1`), API 1.54; the dockerd of an `examples/devbox` container on the same ctrs guest kernel, reached by the Mac client at `tcp://127.0.0.1:23750` through a ctrs published port |
| docker CLI | 29.10.0 |
| Compose | v5.5.0 |
| buildx | v0.39.0 |
| BuildKit | ctrs: v0.35.0 (`moby/buildkit@sha256:aa632b92…`, the managed builder); reference: v0.30.0 (dockerd's) |
| Testcontainers | testcontainers-python 4.15.0, docker-py 7.2.0, Ryuk 0.8.1 |
| Dev Containers | `@devcontainers/cli` 0.91.0 in `node:22-alpine` with Alpine's docker-cli 29.9.3 and buildx 0.38.1 |

| Suite | ctrs passed / failed | Reference passed / failed |
| --- | --- | --- |
| `tests/compose.py` (at `785ca09`) | 134 / 0 | 134 / 0 |
| `tests/ecosystem/testcontainers.py` (D4 lane) | 11 / 0 with defaults | 11 / 0 |
| `tests/ecosystem/devcontainer.py` (at `785ca09`) | 12 / 0 | 12 / 0 |
| `conformance/http/connection-close.py` | pass (D4 lane) | pass |
| `tests/e2e.sh` (ctrs only, at `b55b14e` with the 2026-11-28 iocost `Image`) | 560 / 0 | — |

The reference sees Mac paths through ctrs's own virtiofs, so it is not an
independent oracle for Mac-boundary file behavior; OrbStack is, and was not
run. The bind-event checks, which failed at `8354088` on an older guest kernel, pass in the `785ca09` run.

**Rows:** 140 — verified 131, unqualified 0, refused 9, wrong 0. Mixed rows count by their first status. Kubernetes is the one excluded row.

This summary is not a count of fully compatible behaviors. A verified row
can still disclose a mismatch or partial refusal in Notes; those exceptions
remain open. D3 will split them into independently asserted cases rather
than treating the first status as parity for the whole row. The shared
guest-kernel reference also cannot qualify missing host/kernel features
merely because both engines fail the same way.

This table measures the engine through stock clients. `ctrs client` is
qualified separately in [client-compatibility.md](client-compatibility.md);
these results do not establish native-client support.

## Containers: create fields

| Field | Status | Evidence | Notes |
| --- | --- | --- | --- |
| Image, Cmd, Entrypoint (moby merge, empty Cmd) | verified | e2e `entrypoint`, `entrypoint-image`, `create-empty-cmd` | |
| Env, WorkingDir, User, Hostname, Domainname | verified | e2e `env`, `env-image`, `workdir*`, `user-*`, `hostname-*`, `domainname*`; compat-semantics `env-*` | the container's own variables come before the image's in `Config.Env`, and the process environment follows Docker's order |
| Labels | verified | e2e `filter-label*`; compose label scoping | |
| Tty, OpenStdin, ConsoleSize | verified | e2e `tty-*`, `stdin-*` | without `StdinOnce`, as after `docker run -di`, a client's end of input is not the program's; Docker ends such an attach then, ctrs goes on sending the output |
| Healthcheck (image and request, start period) | verified | compose `build-wait-healthy-on-return`, `wait-unhealthy-status`, `deps-*` | |
| StopSignal, StopTimeout | verified | e2e `stop-signal*` | |
| RestartPolicy | verified | e2e `on-failure`, `always`, `stop-ends-always`; compose `recovery-restart-policy-honored` | |
| AutoRemove | verified | e2e `rm-with-restart-refused` and every `--rm` run | |
| Binds and Mounts: bind, volume (copy-up, nocopy), tmpfs, image (another image's filesystem, read-only, `ImageOptions.Subpath`) | verified | e2e `bind-read`, `bind-write`, `bind-ro`, `bind-file`, `vol-*`, `tmpfs*`, `image-mount*`, `anon-from-image`; compose `bind-*` | an image mount stacks the image's unpacked layers into a read-only overlay in the guest, and the image is kept while a container mounts it, as Docker keeps it; the overlay is unmounted when the last container started with it is removed, as Docker releases the layer at `rm`; an image that is not here is a create-time 404 with no pull, as in Docker |
| Bind change notification: Mac edits raise inotify events | verified | e2e `bind-inotify-*`, `bind-mixed-writer`, `bind-root-churn`, `bind-rescan-keeps-mounts` | |
| Bind file identity: `lstat`, `stat` and `fstat` of one file agree across lookups, opens and rewrites, so GNU `cp` and Python's `shutil.rmtree` accept bind-mounted files | verified | e2e `bind-identity*` (root, non-root, and a container-filesystem control) | on macOS `st_ino` is the virtiofs server's own number, not the Mac file's inode, and a file the guest has evicted (unused, past the 65,536-inode bound or under memory pressure) gets a new one at its next lookup (CTRS-230) |
| Bind sources through symlinks, spaces, non-ASCII | verified | compose `bind-symlinked-project-up`, `bind-through-symlink-cli`, `bind-unicode-space-path` | |
| Mounts: missing bind source | verified | e2e `bind-mount-missing`; compose `bind-missing-source-refused` | |
| Mounts: volume driver options (`type=nfs`, `o=bind`) | verified | compat-semantics `volume-*` | `type=none,o=bind`, `ro`, a missing device, tmpfs size/uid/mode and option errors; NFS and CIFS mounts fail as `no such device` on both engines, since the guest kernel has neither client |
| Mounts: `npipe`, `cluster` types | refused | `api.rs` `mounts` | an image mount's `ImageOptions` is read, other kinds' options on it are refused |
| Mounts: BindOptions (Propagation, NonRecursive, ReadOnlyNonRecursive, ReadOnlyForceRecursive, CreateMountpoint) | verified | compat-semantics `bind-*`, `propagation-*` | read-only binds are recursive, as Docker 25+ |
| Mounts: VolumeOptions.Subpath, ImageOptions.Subpath | verified | compat-semantics `volume-subpath*`; e2e `image-mount-subpath` | escapes refused; an image subpath that is not there fails the start, as in Docker |
| VolumesFrom | verified | compat-semantics `volumes-from*`; compose `volumes-from-mounts` | a VolumeDriver other than `local` is refused |
| Memory, NanoCpus, CpuQuota/CpuPeriod, CpuShares, PidsLimit | verified | e2e `limit-*`, `oom-kill` | |
| CpusetCpus, CpusetMems | verified | compat-semantics `cpuset-*`, `update-cpuset` | |
| MemoryReservation, MemorySwap; MemorySwappiness | verified; warned | compat-semantics `memory-*`, `*-discarded` | swappiness gets Docker's discard warning on cgroup v2 |
| OomScoreAdj, Blkio*, device throttles; OomKillDisable; CpuRealtime* | verified; warned; refused | compat-semantics `oom-score-adj*`, `blkio-*`, `device-read-bps*`, `device-write-iops*`, `device-limits-unlimited`, `update-blkio-weight`, `cpu-rt-*` | blkio weight and device bps/iops limits take effect on the 2026-11-28 guest kernel (iocost, throttling), as on the reference there; per-device weights need BFQ and are ignored on both; on a native Linux Docker host (threadripper, 2026-12-18, 4a262b94) the same checks pass against runc with BFQ's `io.bfq.weight` in place of iocost's `io.weight`, on a loop disk the cell gives each engine |
| ShmSize | verified | e2e `shm-size`, `shm-default` | |
| Ulimits | verified | compat-semantics `ulimit-*` | a refused ulimit fails the start with 125; defaults are the engine host's limits on both (`nofile` 1048576) |
| Sysctls | verified | e2e `unpriv-sysctl-wins`; compat-semantics `host-network-sysctl-fails-start` | with `--network host` a `net.*` sysctl fails the start in runc's words and leaves the container `created` |
| Devices, DeviceCgroupRules, GroupAdd | verified | compat-semantics `device-*`, `group-add-*` | |
| DeviceRequests (`--gpus`) | refused | `hostopts::check_device_requests` | |
| Init | verified | compat-semantics `init-*` | PID 1 is `/sbin/docker-init -- PROGRAM`, the agent's own binary mounted read-only |
| Privileged, CapAdd, CapDrop | verified | e2e `priv-*`, `cap-*` | |
| ReadonlyRootfs | verified | e2e `read-only*` | |
| SecurityOpt `seccomp=unconfined`, `no-new-privileges` | verified | e2e `seccomp-unconfined`, `no-new-privs` | |
| SecurityOpt: custom seccomp profile, no-new-privileges, systempaths, writable-cgroups; apparmor and label | verified; same as reference | compat-semantics `seccomp-*`, `no-new-privileges*`, `masked-*`, `writable-cgroups`, `apparmor-no-lsm` | the guest kernel has no LSM, as on the reference |
| PidMode, IpcMode, UTSMode (host, container, shareable, none) | verified | compat-semantics `pid-*`, `ipc-*`, `uts-*` | |
| CgroupnsMode, CgroupParent, UsernsMode host; other UsernsMode values | verified; same as reference | compat-semantics `cgroupns-*`, `cgroup-parent`, `userns-host` | |
| NetworkMode bridge, none, host, `container:` | verified | e2e `none-*`, `host-net`, `netns-*` | |
| NetworkingConfig: several networks, aliases, IPv4/IPv6 address, MAC | verified | e2e `static-*`, `ipv6-static*`, `dns-alias`; compose `scale-dns-every-replica` | |
| PortBindings, PublishAllPorts, ExposedPorts | verified | e2e `port-*`, `udp-*`; `ports::tests::*`, `a_port_is_not_published_from_an_internal_network` | with `--network host` on a Linux host they are dropped with Docker's warning; on a Mac, where that network is the VM's, they are published all the same. Ports are taken before the program runs, so a clash leaves the container `Created` with exit code 128; `a-b:80` takes the first free host port of the range; a quiet connection stays open, but one whose container has ended its side is closed after five quiet minutes; at most 1024 relayed connections at once, 64 from one other machine; a container on `--internal` networks alone publishes none, as in Docker |
| Dns, DnsSearch, DnsOptions, ExtraHosts, Links | verified | e2e `dns-*`, `add-host`, `host-gateway`, `link-*`; `containers_know_the_names_that_their_host_knows`, `a_link_on_a_network_follows_the_container_it_names`, `a_link_on_the_default_bridge_follows_the_container_it_names` | links on a user-defined network, of a create or a connect, are names that the container's own DNS server looks up, as with Docker; on the default bridge they are lines in /etc/hosts, which follow the container they name to a new address. On a Linux host the machine's search domains and options are inherited, as with Docker, and read again at each start; an IPv6 nameserver of the host is used on `--network host` alone. On a user network `ndots:0` is set for inherited search domains, not for `--dns-search` |
| LogConfig `json-file`, `local`, `none`, max-size/max-file, mode, details | verified | compat-semantics `log-*`, `log-non-blocking-*`, `log-json-file-keeps-everything`, `log-local-keeps-20m-by-5`, `log-max-size-negative` | rotation defaults match Docker (json-file unbounded unless `max-size`; `local` 20 MiB × 5); lines up to 16 KiB stay whole; option values are checked when the logger starts, in Docker's words; rotated files are gzipped when `compress=true`; `LogPath` shows only for json-file after its first start |
| LogConfig syslog, gelf, fluentd; other drivers | verified; refused | compat-semantics `syslog-*`, `gelf-*`, `fluentd-*`, `log-driver-unknown`, `log-blocking-*`, `log-non-blocking-*`; `fluentd-async-connect`, `fluentd-read-timeout`, `fluentd-async-reconnect-interval` | in blocking mode a slow destination holds back only its own container, as on Docker; after a kill ctrs delivers every held line where Docker drops them; TLS transports refused; fluentd options are validated as moby's driver does and reconnects follow fluent-logger's schedule; request-ack and TLS are refused |
| `platform` query | verified | e2e `rosetta-*`, `rosetta-run-default`, `native-again`; compat-buildx `load-multiplatform-oci` `run --platform`; compat-semantics `create-platform-mismatch-warns` | a stored index's other platform runs, amd64 under Rosetta; without `--platform` a name runs the host platform of its root, whichever was pulled last |
| `/.dockerenv` in the container | verified | compat-semantics `dockerenv*` | |

## Containers: operations

| Operation | Status | Evidence | Notes |
| --- | --- | --- | --- |
| start, stop, restart, kill | verified | e2e lifecycle section; compat-semantics `start-*`, `kill-*`, `start-failure-*`, `finishedat-*` | a start keeps `FinishedAt`; a failed first start stays `created` with zero times, a later one stays `exited` with its last run's times, both with `State.Error`; start of a running or restarting container answers 304, paused 409, stop of a stopped one 304; only SIGKILL or the stop signal calls off a restart; a restart keeps a `--rm` container with its files, on an agent of protocol 21 (an older one's is refused, and runs on); of several restarts at the same time each ends the run it found (`crates/ctrs-init/tests/real_engine.rs`) |
| wait (`not-running`) | verified | e2e `wait`; compose `exit-code-from` | `next-exit`, `removed` unqualified; any other condition is refused 400 |
| attach (hijacked stream, exit code) | verified | e2e `start-attach`; compose `attach-exit-code`; `api::tests::attach_refuses_the_detach_keys_docker_refuses`; `tests/slow-reader.sh` | `/attach/ws` refused (not routed); with `logs`, the container's log is sent first, and without `stream` nothing after it (`an_attach_that_asks_for_the_log_gets_it`, `a_client_that_attaches_after_the_log_gets_each_piece_once`); an unfinished line is sent too, where Docker leaves it out and can lose or repeat what is said meanwhile; a paused container is refused 409; a `detachKeys` moby/term cannot read is refused 400 `Invalid detach keys (KEYS) provided` before the container is looked up, as moby's `ContainerAttach` does; a client that reads more slowly than the container writes holds the container's output back, as on Docker, with at most 5 MiB of it held in the daemon for that client. The exit follows the output on the container's own connection. Once the container has exited, a client that has the rest queued for it is never cut, and one that keeps reading gets the rest for up to 60 s: one that reads something at least every 2 s, about 32 KiB/s, is not cut, and about 210 KiB/s drains in 60 s the up to 12.5 MiB that can be in flight at the exit. One that takes nothing for 2 s, as Docker gives attached streams 2 s after an exit, has its stream cut, and `wait`, inspect and the restart policy go on. A SIGKILL, including a stop's once its timeout passes, `rm -f` and the daemon's shutdown cut a client still without room 2 s after their signal; a stop's own signal does not, as the container may run on until its timeout (`tests/slow-reader.sh`). A cut stream ends with a system-error frame, which the Docker CLI reports as `error from daemon in stream`, exiting non-zero; a TTY's raw stream has no way to say so, and just ends. With an agent of the previous protocol, which does not say when it reaps a process, a stop, SIGKILL, `rm -f` and shutdown still free a stalled client, but an exit of the container's own, and so its restart, waits until that client reads or goes. Output on the guest's shared connection, which a process uses when its own could not be opened, never waits: a client 4 MiB behind there is cut, never a piece left out. A process whose own connection fails mid-stream goes back to the shared connection, and the output the agent held for that connection (up to 8 MiB) is lost, as before #134 |
| exec create/start/inspect, tty, stdin, user, workdir | verified | e2e `exec*`; compose `run-stdin-full-duplex`; compat-semantics `exec-unknown-user`; `tests/slow-reader.sh` | an unknown `-u` user fails in moby's words, in-stream where Docker refuses before attaching; a slow client holds the exec's output back as for attach, and after the exec exits holds its exit code back from inspect as long as it keeps reading (at least about 32 KiB/s, and at most 60 s), or 2 s once it takes nothing or its container is killed; a cut stream ends with Docker's system error, so `docker exec` exits non-zero rather than with a truncated output and the process's status. The engine's own execs (health checks, BuildKit) are never cut on their own connection, and on the shared one only past 256 MiB, which fails the build |
| logs (follow to exit, stdout/stderr) | verified | e2e `logs`; compose `logs-follow-streams-to-exit`; `tests/slow-reader.sh` | a follower more than 1 MiB behind reads on from the log files and holds nothing back, with a descriptor open for each newer file (up to `max-file`) once its file has rotated away; it misses only what rotation deletes before it gets there, and reads to the end of a `--rm` container's files after they are removed |
| logs since/until/tail/timestamps | verified | compat-semantics `logs-*` | timestamps are stamped by the guest to the nanosecond since CTRS-175 (`logs-timestamps-nanoseconds`; macOS run pending) |
| stats (stream, one-shot, memory, pids) | verified | e2e `stats*`; compat-semantics `stats-not-running-*`; `stats-running-os-type` | a stopped container's stats are Docker's empty sample with its name; CPU throttling and `num_procs` always zero |
| top | verified | e2e `top*`; compat-semantics `top-*` | `ps_args` run through a guest `ps` that follows procps-ng 4.0.5; users other than root show as numbers (the engine host has no account database), the first process is the agent's child, and specifiers needing systemd, SELinux, NUMA or capability names are refused by name |
| update: memory, CPU quota/shares, pids, restart policy | verified | e2e `update-*`; compat-semantics `error-update-*`, `error-restart-policy-*` | |
| update: every resource field | verified | compat-semantics `update-*` | real-time CPU fields refused on update (the reference accepts them with no effect) |
| rename, pause, unpause | verified | e2e `rename*`, `pause*`, `unpause*`; compat-semantics `error-rename-*`, `error-pause-paused`, `error-unpause-not-paused` | |
| export, diff, commit | verified | e2e `export*`, `diff-*`, `commit*`; compat-semantics `commit-history-*`; `export-dir-names`; compat-semantics `commit-layer-gzipped`, `save-commit-*`, `commit-repo-digest` | commit history records the container's command; a commit's layer is gzipped and the image is stored under Docker's OCI manifest; the commit ID is its OCI manifest digest; a commit's layer carries a file's `security.capability` as `SCHILY.xattr.security.capability`, the one extended attribute moby's tar writer keeps, so a `setcap`'d binary keeps its capability (CTRS-215) |
| archive GET/HEAD, PUT relative members | verified | e2e `cp-*`; compat-semantics `cp-*-member-names` | |
| archive PUT absolute member names with `noOverwriteDirNonDir` | verified | compat-semantics `archive-absolute-member*`; compose `secrets-injected-up` | |
| archive of a container that is not running, below its volumes and binds | needs verification | `ctrs-init` `copy::tests::a_stopped_containers_volumes_and_binds_take_part_in_a_copy` | they are mounted for the copy, a new volume filled from the image first; a tmpfs is not |
| archive PUT of bzip2, xz and zstd archives | needs verification | compat-semantics `cp-in-bzip2`, `cp-in-xz`, `cp-in-zstd`, `cp-in-xz-cut`; `cp-in-bzip2-cut` | decoded in process by XSH, including zstd with leading skippable frames; a failing decoder is a 500 |
| remove (force, volumes) | verified | e2e `rm-*`, `rm-v-anon`, `rm-anon-default-kept` | |
| prune (label filter) | verified | e2e `container-prune`, `pruned-gone`; compat-semantics `container-prune-*` | reclaimed space matches Docker for containers that ran; a never-started container has no writable layer yet and frees 0 where Docker frees 4,096 bytes (accepted difference) |
| list filters | verified | e2e `filter-*`; `engine::record_compat_tests::containers_are_found_by_port_network_name_and_age`; `goregex::tests::*` | every filter of `ps`, `images`, `volume ls` and `network ls`; a name is a Go regular expression; a value that Docker refuses is refused |
| run/exec of a program that cannot run (125/126/127/255) | verified | compat-semantics `programs`, `start-error-*`, `classic-build-api-quiet` | start errors use runc's wording as Docker does; a bind's source is named as the client gave it; classic `q=1` sends only the image ID |
| `stop -s`/`restart -s`, `--stop-signal`, image STOPSIGNAL | verified | compat-semantics `stop` section | signal numbers Linux lacks are refused where Docker kills after 2 s |
| list order (newest first) and `-n`/`-l` limits | verified | compat-semantics `ps-order-*` | |
| `ps -s` and `inspect -s` (`SizeRw`, `SizeRootFs`) | verified | compat-semantics `container-size-*`, `rootfs-adds-the-init-layer` | |
| inspect `HostConfig.Binds` and `VolumesFrom`, `ImageManifestDescriptor`, host files and sandbox | verified | compat-semantics `api-inspect-binds`, `api-inspect-volumes-from`, `api-inspect-no-binds`, `api-inspect-empty-binds`, `api-inspect-unstarted-host-files`; `daemon::api` `inspect_shows_the_recorded_binds_volumes_from_and_manifest_descriptor`; `daemon::engine` `record_compat_tests` | `Binds` and `VolumesFrom` are the lists the create request gave (null for none, `[]` for an empty list, `--mount` mounts in neither), and the manifest descriptor is the one recorded at create, so it outlives its image in inspect and list as in moby. They are additive, defaulted fields of `containers.json`: an older engine ignores them, and rewrites the record without them; a record without them shows null lists and looks the descriptor up in the image store, so it has none once the image is gone. `ResolvConfPath`, `HostnamePath`, `HostsPath`, `NetworkSettings.SandboxID` and `SandboxKey` are always the empty string: ctrs keeps no `resolv.conf`, `hostname` or `hosts` file and no network namespace on the host, where Docker shows a path or key once the container runs (and empty before). `Declared.image_target` keeps the target at create while `spec.image_id` retains the config digest. Older engines ignore the optional field and drop it on rewrite. On startup, older records recover the target when all matching config records agree and otherwise show the config ID. ctrs refuses `rmi` of an image a container uses, so the descriptor outlives it only if the image's record is lost (CTRS-178, CTRS-198) |
| checkpoint | refused | not routed | |

## Images

| Operation | Status | Evidence | Notes |
| --- | --- | --- | --- |
| pull (tag, digest, platform, auth, missing) | verified | e2e `pull-*`, `rosetta-*`, `pull-auth`, `pull-no-auth`; compat-semantics `image-size-attestation-here`; `pull-other-architecture`, `image-pull-*`; `pull-moved-target`, `pull-unchanged-is-up-to-date`; `pull-progress-layer-lines`; `save-pulled-referrers`; `ctrs-image` `transport::tests::a_refused_connection_reads_as_moby_words_it`, `registry::tests::a_pull_that_cannot_be_resolved_names_the_reference_and_the_request` | the selected platform's attestation manifest, config and statements are fetched; an unchanged pull says `Image is up to date` with no layer lines; a pull unpacks its layers before it completes; progress shows Docker's per-layer lines (`Pulling fs layer`, `Downloading`, `Download complete`, `Extracting`, `Pull complete`) and each layer unpacks as its download ends; the registry's referrers (signatures, sigstore bundles) for the pulled attestation are fetched and kept; a pull that cannot reach the registry fails in moby's words (`failed to resolve reference "REF": failed to do request: Head "URL": dial tcp …: connect: connection refused`, containerd's resolver over Go's net error), and a TLS failure keeps the transport's wording until CTRS-150 maps Go's x509 text |
| pull `--all-tags` | verified | e2e `pull-all-tags*` | registry names that are not valid tags are skipped, as moby skips them |
| push (auth, RepoDigest) | verified | e2e `push*`; compat-buildx `push`, `multiplatform-push` | built and loaded images push their stored root, so the registry digest is the RepoDigest; a root missing platforms, as a pull's does, pushes the one present, with Docker's message; after that push RepoDigests name the pushed manifest, where Docker 29 names the index |
| tag, remove | verified | e2e `tag*`, `rmi*`, `dangling-*`; compat-semantics `image-tag-*`, `image-rm-name-invalid`; `rmi-id-*` | `rmi -f` of an in-use name untags and keeps the image dangling; `rmi -f` by ID of an image a stopped container uses is refused, where Docker deletes it; `rmi` by ID of a twice-tagged image is refused unless forced, then untags every name; the unpacked layers nothing else uses are freed in the background, with containers running (`tests/layer_collection.rs`) |
| save, load (docker archive) | verified | e2e `save`, `load*`; compat-buildx `load-multiplatform-oci`, `load-sbom-oci`, save-root checks; compat-semantics `save-pulled-source`, `save-tag-keeps-source`, `save-pushed-source`; `save-pulled-annotations`, `save-built-annotations`; `save-pulled-referrers`, `load-keeps-referrers`; e2e `mp-*`, `api::platform_archive_tests`, `archive::tests::a_saved_platform_holds_that_platform_alone`, `a_load_of_a_platform_keeps_that_platform_alone`, `a_compressed_archive_is_loaded` | an archive compressed with gzip, bzip2, xz or zstd loads as its tar does; rooted images also save as an OCI layout (`index.json`, `oci-layout`); a pull's names the registry's index; `index.json` carries Docker's `containerd.io/distribution.source.*` annotations; commits and imports save as a full OCI layout; `--platform` (API 1.48, several from 1.52) saves the requested platforms only, one of them as the archive's root and manifest.json entry, as moby's `ExportImage` with containerd's `archive.WithPlatform` writes it, and loads only them, the loaded platform's manifest becoming the image's root |
| remove `--platform` (API 1.50) | verified | e2e `mp-rmi-*`, `api::platform_archive_tests::an_rmi_of_one_platform_frees_that_platform_alone` | one platform's content goes — the manifest, its config and its layers — and the image, its other platforms and its names stay, as moby's containerd `deleteImagePlatforms` does; unlike moby it keeps a blob another image record still reaches; `force` is required in moby's words; the record points at a platform still here when its own went, where moby's target is the index; a platform the image lacks is a 404 naming it |
| import (tar and gzip; file, stdin, URL; `--change`, `--platform`, `--message`) | verified | compat-semantics `import-*`; `import-empty-file`; `import-layer-gzip-kept`, `import-layer-tar-gzipped`, `import-size-unpacked`; `save-import-*`, `import-repo-digest` | gzip and zstd layers are stored as sent, others gzipped, and the layer unpacks at import |
| import of bzip2, xz and zstd archives | needs verification | compat-semantics `import-bzip2`, `import-xz`, `import-xz-cut`, `import-zstd`, `import-zstd-skippable`; `import-layer-bzip2-gzipped`, `import-layer-xz-gzipped`, `import-layer-zstd-kept`, `import-layer-zstd-skippable-kept`; `import-bzip2-cut` | decoded in process by XSH; the engine preserves leading zstd skippable frames in the stored blob and skips them when unpacking the layer; a cut bzip2 stream fails as `unexpected EOF` |
| history, inspect | verified | e2e `history*`, `image-inspect-*`; compat-semantics `image-name-*`, `image-path-*`; `import-no-variant`, `inspect-*` | an empty `Variant` is omitted; image IDs use the stored index or manifest digest. Platform-specific inspect uses the selected manifest. Records without a root keep their config ID. Both target and config IDs remain valid lookup keys (CTRS-178). `Metadata.LastTagTime` is the time the image arrived (a pull or load) where Docker's is its last tag, zero for a built image (CTRS-178) |
| search | verified | e2e `search*` | |
| image list `Size`, `Manifests`, `Containers` at API 1.47 to 1.54 | verified | compat-semantics `image-size-*`; `image-size-unpacked-at-pull`, `import-size-unpacked`; compat-semantics `api-*` | pulled and imported images count their unpacked layers; `Containers` is counted from 1.51 (-1 before), `Descriptor` from 1.48, `identity` from 1.54 |
| missing-image errors (`x:latest`, platform wording) | verified | compat-semantics `no-such-image-*` | |
| list `reference` and `dangling` filters | verified | e2e `filter-images-*`, `dangling-*`; compat-semantics `images-reference-*` | `reference` matches as Go's `path.Match` does, registry ports included |
| list `label` filter | verified | compat-semantics `images-label-*` | |
| dangling images after a re-tag | verified | e2e `dangling-*`, `pull-moved-tag*` | ctrs keeps no dangling copy of an image another tag still holds, which Docker lists only under `dangling=true`; blobs of an image a rebuild drops are collected (e2e `rebuild-store-bounded`) |
| prune with `label` or `until` filter | verified | compat-semantics `image-prune-*`; Testcontainers `ryuk-prune-keeps-unlabelled-images`; `image-prune-reclaims-only-freed-blobs`; `real_engine::a_prune_removes_nothing_when_it_cannot_read_its_filter` | for an image, `until` goes by when it came here, as in Docker's containerd store |
| distribution inspect | verified | `a_registry_says_what_it_has_under_a_name` | the platforms of an image for one platform are read from its config whichever format its manifest has; Docker reads it for its own format alone. A name that the registry does not have is a 404 in a pull's words |

## Build

`tests/compat-buildx.sh <default|container>` checks each artifact (image contents, tags, architecture, metadata, registry manifests) on any engine. The latest ctrs run at `785ca09` passed default 168/168 and container 128/128. The earlier `d670da8` result (default 131/133, container 117/117) and earlier reference result (default 154/154, container 129/129) are historical suite revisions, not paired coverage denominators for the latest run.

| Surface | Status | Evidence | Notes |
| --- | --- | --- | --- |
| Default driver, `-t NAME` (with and without a tag), `--load` | verified | compat-buildx `tagged`, `load`; compose `build-default-name-normalized`, `build-result-in-local-store`; compat-semantics `save-built-root`, `save-attested-root` | `NAME` is stored as `NAME:latest` (CTRS-22); builds store Docker v2 media types and attestations as image manifests |
| Default driver, untagged build | verified | compat-buildx `untagged` | the printed ID runs in full and short form and lists as `<none>` |
| Default driver `--push`, `-o type=image`, push without a local copy | verified | compat-buildx `push`, `output-image`, `push-nostore`, `push-loopback`, `loopback-steps`, both drivers and the Linux engine | a push to `127.0.0.1:PORT` or `localhost:PORT` reaches the engine host's loopback; build steps keep their own loopback; `[::1]:PORT` is not redirected |
| OCI, tar, local and `type=docker,dest=` exports; multiple outputs | verified | compat-buildx `oci-dest`, `tar-dest`, `local-dest`, `docker-dest`, `multi-output*`, `oci-dest-large` (named only); `buildgrpc::tests::every_exporter_builds_at_dockerds_compatibility_version`, `the_session_gives_back_every_byte_it_delivers` | the proxy reads each request's `:path` to find `Control/Solve`, so every exporter type (`docker`, `oci`, `tar`, `local`, `image`, and the `moby` export it rewrites) builds at dockerd's BuildKit compatibility version 0.15, as dockerd's BuildKit (v0.30) does, not the managed BuildKit's 0.31 default; an export larger than the 1 GiB h2 window each hop grants up front arrives whole (CTRS-234) |
| Annotations | verified | compat-buildx `annotation-push`, `annotation-store` | |
| docker-container builder, every case above | verified | compat-buildx `container` | |
| Secrets, SSH, registry auth, named contexts (directory and `docker-image://`), cache local/registry/inline, Bake | verified | compat-buildx `secret`, `ssh`, `auth`, `contexts`, `context-local-image`, `cache-*`, `bake` | both drivers |
| Build cache survives engine restart | verified | compose `build-cache-survives-engine-restart`; compat-buildx `engine-restart` | |
| BuildKit API reachable only through the engine | verified | compat-buildx `builder-unreachable`, both drivers and the Linux engine | buildkitd listens on its unix socket only and the engine reaches it with `buildctl dial-stdio`, as buildx's docker-container driver does; a fresh context upload is about 16% slower |
| Build cache prune filters | verified | compat-semantics `build-prune-*` | `label`/`label!` accepted and ignored as moby does; a filter with two values is refused |
| Build cancellation by the buildx client | verified | compat-buildx `cancel` on both drivers; compose `cancel-build-*` | on macOS the docker CLI forwards SIGINT to buildx only with a TMPDIR of at most 59 bytes, on any engine (CTRS-41); compose's cases signal the process group and pass with any TMPDIR |
| Builder restart | verified | compat-buildx `builder-restart` | |
| Build error propagation | verified | e2e `build-fails`; compose `build-error-propagates` | |
| Local multi-platform index, explicit SBOM and provenance, `docker load` of a multi-platform archive | verified | compat-buildx `multiplatform-image`, `attest-image`, `load-multiplatform-oci`, `load-sbom-oci` | `--load` of these is still refused by buildx, since ctrs reports no containerd store |
| Other platforms of a default-driver multi-platform build from a locally pulled base | verified | compat-buildx `multiplatform-image`, `load-multiplatform-oci` `run --platform linux/amd64` | pulls keep the registry's index as their root; a base pulled before `da6606a` must be pulled again |
| buildx automatic provenance in the local copy | verified | compat-buildx `provenance-default` | |
| `docker load` of a single-platform OCI layout | verified | compat-buildx `load-oci` | |
| Classic builder (`/build`) | verified | compat-semantics `classic-build-*` | progress output is BuildKit's, not `Step N/M` |

## Networks, volumes and system

| Surface | Status | Evidence | Notes |
| --- | --- | --- | --- |
| Network create (bridge), IPAM, internal, IPv6, IPv6-only | verified | e2e networking, `ipam-*`, `internal-*`, `ipv6-*` | |
| Network drivers other than bridge | refused | `api.rs` `network_create` | |
| Network driver options (bridge) | verified; refused | compat-semantics `bridge-*`, `bridge-host-ipv*`, `bridge-refused-host_ipv*`; MTU 1400 on `eth0`, `eth1` and the bridge, matching the reference | `gateway_mode_*` `routed`/`nat-unprotected` and non-empty `trusted_host_interfaces` are refused: nothing outside the VM can route to container addresses; in the VM a non-bridge `bridge.name` is refused at the network's first start, not at create; an existing bridge ctrs did not make is refused, not adopted; a bridge appears with its network's first container, the default one with a container on any bridge network; `host_ipv4`/`host_ipv6` get Docker's parse error and are otherwise refused: the VM masquerades every network to its one address |
| Network inspect, list filters, remove, in-use refusal | verified | e2e `network-*`, `filter-network-*` | |
| Default gateway by endpoint `GwPriority` | verified | e2e `gw-priority-*`; `net::tests::the_highest_gateway_priority_wins`, `a_priority_tie_goes_to_the_first_network_name`, `internal_endpoints_and_those_without_a_gateway_come_last`, `the_gateway_is_chosen_again_on_connect_and_disconnect` | moby's `Endpoint.Less` / `Sandbox.getGatewayEndpoint`: priority, then network name, for IPv4 and IPv6 separately; chosen again on `network connect` and `disconnect`; the field is ignored before API 1.48, as moby resets it at create |
| Network connect, disconnect, aliases, endpoint `ifname`/`sysctls` | verified | `a_container_is_named_by_its_address_on_every_network`, `a_container_connected_to_a_network_finds_its_names`, `a_container_leaves_its_first_network`, `a_link_on_a_network_follows_the_container_it_names`; e2e `connect*`, `disconnect*`; compat-semantics `endpoint-*`, `sysctl-*`; `dns-names-lifecycle`, `network-lost-keeps-its-id`, `error-disconnect-*`; `endpoint-*` | a top-level `eth0` sysctl moves to the first endpoint as moby's `handleSysctlBC` does; interfaces numbered as the lowest free `ethN`; create-time endpoint `DriverOpts` kept; `--link` and `--link-local-ip` work, at create and at connect; Docker's stray veth on a taken connect name is not copied; each endpoint gets a fresh ID at every start; each endpoint's MAC is a random, locally administered address at every start and connect (`--mac-address` is kept), announced to its neighbours with unsolicited ARP and NA, as Docker 28 does; /etc/hosts names the container by its addresses on every network it is on; one on the default bridge gets 127.0.0.11 as its nameserver with its first user network, unless it changed its resolv.conf; a container can leave its first network too, and its published ports then go by the next; one on the host's network can't leave it, stopped or not |
| Missing network at create and start; extra networks at start | verified | compat-semantics `network-missing-*`, `network-extra-*`, `failed-start-names-gone` | create succeeds and start fails with `failed to set up container networking: network X not found`; extra networks connect before the program runs and a failed attach fails the start; a failed start takes the container's names back from the network's DNS; with a missing main network and an extra one, Docker answers either wording depending on Go map order, and ctrs always gives the first |
| Network prune | verified | compat-semantics `network-prune-*` | |
| Embedded DNS: names, aliases, `<name>.<network>`, reverse lookups, UDP and TCP | verified | `dns::tests::*`, `net::tests::embedded_dns_leaves_port_53_to_the_container`; e2e `dns-*` | a container with only internal networks gets SERVFAIL for outside names, unless its own `--dns` server on such a network answers; up to three servers are asked in turn, the next one after a failure, a refusal or a second of silence |
| Published TCP port from inside a container via the bridge gateway | verified | e2e `port-gateway`, `port-gateway-other-network`, `port-gateway-peer`, `port-gateway-not-loopback-binding`, `the_default_bridge_is_there_beside_another_network` | the published container sees its own gateway as the peer; the default bridge's address (172.17.0.1) is there once a container on any network runs, another network's once one on it does |
| Published UDP port, or a container's own published port, via the gateway | verified | e2e `port-gateway-self`, `port-gateway-udp`, `port-gateway-udp-other-network`, `port-gateway-udp-self`, `port-gateway-udp-not-loopback-binding` | port 53 at a container's own gateway stays the embedded DNS; bridge ports are in hairpin mode, so a container gets its own broadcasts back |
| `host.docker.internal` when the macOS firewall has not allowed the ctrs binary | verified | `ports::tests::the_nat_relay_is_announced_only_after_the_probe_reaches_it`; e2e `host-internal*` | host traffic stays on vsock until a probe reaches the NAT relay; the allowed NAT path is not run end to end |
| Fixed published port beside another program's listener in the other address form | verified | e2e `port-shared-with-wildcard`, `port-shared-with-address` | refused with the holder named, as Docker refuses it |
| Volume create, inspect, list filters, remove, in-use refusal, prune | verified | e2e `vol-*`, `filter-volume-*` | `Mountpoint` stays under `/var/lib/ctrs/volumes`, the real path on a Linux host; a new volume takes over a directory already there under its name, with its data |
| Volume drivers other than local | refused | `api.rs` `volume_create` | |
| `/_ping`, `/version`, `/info`, `/auth` | verified | e2e engine section, `login*`; compat-semantics `ping-*`, `info-swarm-inactive` | `Swarm.LocalNodeState` is `inactive` |
| API ready when the socket accepts | verified | compose `*-api-ready-contract` | |
| A request for an API version outside 1.40–1.54 | verified | `http::version_tests`; compat-semantics `api-version-*` | refused in moby's words (JSON 400; plain text below 1.24) |
| Each API version's request and response, 1.40–1.54 | verified | compat-semantics `api` section (99 checks against the reference at 1.47 to 1.54) | responses are written in moby's field order; older behaviour is kept behind each version, as moby keeps it |
| API 1.48–1.53 features: `Identity` signature part | refused | compat-semantics `api-*` refusal checks; `api::tests::an_images_identity_names_its_builds_and_its_pulls` | refused with an error rather than ignored, permanently by owner decision (CTRS-197, 2026-12-18); image mounts (1.48), `save`/`load --platform` and `rmi --platform` are served (CTRS-194, CTRS-195, CTRS-196); `Identity.Build` names the build refs that stored an image and when they ran (`buildrefs.json`), in moby's shape, and `Identity.Signature` stays absent: moby fills it only by verifying sigstore bundles, which needs a signature-verification dependency ctrs does not take (owner decision, 2026-12-18) |
| HTTP `Connection: close` and HTTP/1.0 | verified | `conformance/http/connection-close.py`; `http::persistence_tests` | ctrs answers `HTTP/1.1` where Docker answers `HTTP/1.0`, and streams chunked to HTTP/1.0 clients |
| events (since/until, type, container, label filters) | verified | e2e `events*`; compose `run-die-event-exit-code`; compat-semantics `events-until-replays`, `engine` section (engine stop and start: kill, stop, die and a clean end; `on-failure` restarts at start) | `daemon`, `scope` filters accepted, not applied |
| system df | verified | e2e `system-df*`; `crates/ctrs/tests/left_behind_volumes.rs` | volume directories no volume has are in no Docker field or total; ctrs adds them as `LeftBehindVolumes` (`Name`, `Mountpoint`, `Size`, -1 if not measured), only when there are any. `ctrs client system df` names them on stderr; the Docker CLI ignores the field |
| Engine socket mounted into a container | verified | Testcontainers `ryuk-reaps-session` (override run); Dev Containers builds | |
| Plugins | refused | not routed | out of scope |
| Swarm: swarm, nodes, services, tasks, secrets, configs | refused | not routed | out of scope; Compose file secrets are not Swarm secrets |
| Kubernetes | — | | excluded |

## Compose

Each row is `tests/compose.py`; every check passed on the reference.

| Behavior | Status | Evidence | Notes |
| --- | --- | --- | --- |
| `up --build --wait` returns healthy | verified | `build-wait-*`, `build-context-content` | |
| `up --wait` on an unhealthy service fails | verified | `wait-unhealthy-*` | |
| `service_healthy`, `service_completed_successfully`, failed job, unhealthy dependency | verified | `deps-*` | |
| `--exit-code-from`, `--abort-on-container-exit`, `run` exit code | verified | `exit-code-from*`, `abort-on-container-exit-*`, `run-rm-exit-code` | |
| Recreate on change, `--no-recreate`, `--force-recreate` | verified | `recreate-*`, `no-recreate-*`, `force-recreate-*` | |
| `--scale` up and down, DNS for every replica | verified | `scale-*` | |
| Profiles | verified | `profiles-*` | |
| File secrets and configs: content, read-only, live edit | verified | `secret-file-*`, `config-file-*` | |
| `environment:` secrets, `content:` configs, mode | verified | `secrets-injected-up`, `secret-env-content`, `config-content-*` | |
| `develop.watch` sync, atomic save, burst, delete | verified | `watch-sync-*` | |
| `develop.watch` sync+restart, rebuild | verified | `watch-sync-restart`, `watch-rebuild*` | |
| External network and volume; `down -v` keeps them | verified | `external-*`, `down-v-keeps-*` | |
| Named volume across `down`/`up` and engine restart | verified | `named-volume-survives-*` | |
| Cleanup scoped to the project | verified | `down-v-removes-project-volume`, `down-v-keeps-other-project`, `down-v-keeps-bystander`, `*-cleaned` | |
| Client cancellation during build and during `up` | verified | `cancel-build-*`, `cancelup-*` | |
| Engine restart during `up`; truthful state, convergence | verified | `restartup-*`, `recovery-truthful` | |
| `volumes_from` | verified | `volumes-from-mounts` | |

## Host-boundary contracts

The acceptance contracts of strudel `b64507b`
(`Tests/IntegrationFixtures/compose/README.md` lines 101-138) that earlier
ctrs tests did not cover, mapped onto the rows above; its backend, fixed
port mappings and single project share are not adopted.

- API readiness: `*-api-ready-contract` (verified).
- Streaming, close and error propagation: `logs-follow-streams-to-exit`,
  `attach-exit-code`, `run-stdin-full-duplex`, `run-die-event-exit-code`,
  `build-error-propagates`, `pull-error-propagates` (verified); a requested
  close is honored (`connection-close.py`, verified).
- Bind-source identity: `bind-*` in `tests/compose.py` (verified).
- Build-result locality: `build-result-in-local-store`,
  `build-local-image-no-pull` and tagless names (verified).
- Cache and volume persistence across restart:
  `build-cache-survives-engine-restart`, `named-volume-survives-*` (verified).
- Recovery truthfulness: `recovery-truthful`, `*-state-truthful`,
  `recovery-restart-policy-honored` (verified).
- Cleanup that leaves unrelated state alone: `down-v-keeps-*`, `*-cleaned`
  (verified); label-scoped image prune (verified).

## Guest kernel limits

- **Socket timeouts read back rounded up to the guest's 4 ms tick (CTRS-239).**
  Linux stores `SO_RCVTIMEO` and `SO_SNDTIMEO` in jiffies, rounded up, and the
  guest kernel runs HZ=250: 50,000 us reads back as 52,000 us (python
  3.13-alpine, 7.3.7 guest, 2026-12-05), 1,500 us and 1 us as 4,000 us. A
  program that compares the value read back with the one it set fails there
  and not on a host whose kernel runs HZ=1000, which still rounds up to 1 ms
  (measured on threadripper, HZ=1000: 50,000 us reads back as 50,000 us,
  1,500 us as 2,000 us, 1 us as 1,000 us); Debian and Ubuntu arm64 kernels run
  HZ=250 like the guest. The limit stays: see [decisions.md](decisions.md) (2026-12-18).
  `tests/kernel-features.sh` `syscall-sock-timeout-tick` keeps the rounding within one 4 ms tick.

## Client ecosystem

| Workload | Status | Evidence | Notes |
| --- | --- | --- | --- |
| Testcontainers with defaults, in a container on the engine | verified | `tests/ecosystem/testcontainers.py` | 11/0 on ctrs main `791b8fc` plus the D4 lane |
| Testcontainers with `TESTCONTAINERS_HOST_OVERRIDE=host.docker.internal` | verified | same suite: Postgres, Redis, network name and alias, exec, logs, Ryuk reaping | diagnostic run |
| Testcontainers Ryuk prune | verified | `ryuk-prune-keeps-unlabelled-images` | |
| Dev Containers `up` with local and published features | verified | `tests/ecosystem/devcontainer.py` `up-succeeds` | |

## Running the suites

Each suite takes the engine from `DOCKER_HOST` and refuses to run without it;
`TMPDIR` must be visible to the engine at the same path.

```sh
DOCKER_HOST=unix://$CTRS_SOCKET tests/compose.py              # ENGINE_STOP/ENGINE_START enable the restart cases
DOCKER_HOST=unix://$CTRS_SOCKET tests/ecosystem/testcontainers.py
DOCKER_HOST=unix://$CTRS_SOCKET tests/ecosystem/devcontainer.py
python3 conformance/http/connection-close.py "$CTRS_SOCKET"
CTRS_SOCKET=$CTRS_SOCKET tests/e2e.sh
```
