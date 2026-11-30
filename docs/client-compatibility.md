# Native client compatibility

Results for `ctrs client`, cell by cell, against the pinned Docker CLI.
This is a results table. The plan lives in the
[roadmap campaign](roadmap.md#campaign-native-docker-compatible-client), and
engine results live in [compatibility.md](compatibility.md).

## Cells and statuses

| Cell | Client | Engine | Compared with |
| --- | --- | --- | --- |
| Reference | Docker CLI 29.10.0 | Reference Docker Engine | itself (the expected behavior) |
| Engine | Docker CLI 29.10.0 | ctrs | Reference |
| Client | `ctrs client` | Reference Docker Engine | Reference |
| Integrated | `ctrs client` | ctrs | Engine, and passes only when Engine passes too |

| Status | Meaning |
| --- | --- |
| **verified** | The cell's cases pass in the recorded run. |
| **partial** | Some forms pass; the row names those that do not. |
| **engine gap** | Both clients agree on ctrs, and ctrs differs from the reference engine. The row names the difference. |
| **identity** | The output is the engine's identity (version, kernel, OS), so the engine cell is not compared. The integrated cell is the clients' agreement on ctrs. |
| **state** | The engines hold different objects (the ctrs engine also hosts the reference devbox), so the engine cell is not compared; the integrated cell is the clients' agreement on ctrs. |
| **intentional** | A declared difference of `ctrs client`. |
| **refused** | The client fails explicitly. It never falls back to Docker. |
| **not implemented** | The command fails with `… is not implemented yet; it does not fall back to Docker` (exit 1). |
| **unqualified** | Implemented, with no cell evidence. |
| **ctrs only** | ctrs's own contract; Docker has no equivalent. |

The four-cell runner compares exit status, stdout and stderr. Its declared
normalizations are the client's name in usage and help text, relative times
("3 minutes ago", "Up 2 hours") and the column padding they change, and,
across engines only, object IDs and absolute timestamps. Rows of one image's
repositories, which Docker orders by Go map iteration, compare as a multiset,
and since lane C9 so do the keys `info` prints after `Runtimes:` (CTRS-98).
Lane C3 and C4 cases may declare more, per case: IDs or times within one
engine, image sizes, a redrawn table's distinct frames, and tar listings in
place of archive bytes. Since lane C8 the addresses Go's `fmt` prints for
pointers inside structs read as `0xADDRESS` everywhere, and C8's log-line
cases read logrus's clock as `<time>`. `tests/client/run.py` and
`tests/client/stream_cases.py` document each rule.

## Recorded run

| Identity | Value |
| --- | --- |
| Source | `bc94028` (lane `lane/c1-client-core`), 2026-11-29 04:34 UTC |
| `ctrs client` | `target/debug/ctrs`, sha256 `2ca6d324f41d055de9e5e36fa13c4219400b183f6a33058fc1b00b5429e1372b` |
| Docker CLI | 29.10.0 (Homebrew, `/opt/homebrew/bin/docker`), sha256 `cd9e0b149e447af504421ac7117044d8e17d695d66846a5c4df1312c417c22a3` |
| Reference engine | Docker Engine 29.5.2 (Alpine 3.23 `docker` package, containerd image store), API 1.54, in the `examples/devbox` container `c1ref` with `bip` 10.250.0.1/16 and address pool 10.251.0.0/16 size 24. The devbox runs on a separate private ctrs engine. Both clients reach it at `unix:///tmp/c1ref.sock`, a byte-for-byte relay (`tests/client/relay.py`) to a relay inside the devbox in front of `/var/run/docker.sock`. |
| ctrs engine | A second private ctrs engine (own `CTRS_DATA_DIR`, `CTRS_SOCKET`, `CTRS_STATE_DIR`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.47, guest `Image` sha256 `7d4cf91da6ddf710…` and initramfs `f94ba7f0632ecc3f…` built at the lane base |
| Fixture state | Made on each engine by the Docker CLI before the run: `alpine:3.22`, `busybox:1.37`, the tag `c1/tagged:1`, a running `c1-web` (label `c1.role=web`, port `127.0.0.1:18080->80`) and an exited `c1-exited` |

| Suite | Result |
| --- | --- |
| `tests/client/run.py`, 80 cases | Engine 53 pass, 27 not; Client 80 / 0; Integrated 53 pass, 27 engine gap, 0 fail |
| `cargo test -p ctrs --test client_offline` | 11 / 0. `fixture_cases_match_the_pinned_docker_cli` checks 29 cases against answers the Docker CLI gave for the same fake-engine responses (`tests/client/capture.sh`). |
| `tests/client/plugins.py` (C2, Docker CLI 29.10.0) | 21 / 0 at `134f698` |
| `tests/client/plugins_build.py` (C2) | ctrs 15 / 0; reference 14 / 0 plus one ctrs-only skip, as recorded by lane C2 |

### Lane C3 run

| Identity | Value |
| --- | --- |
| Source | lane `lane/c3-streams`, head `9d184f9`, merged as `dd6fe0f` |
| Reference engine | Docker Engine 29.5.2 (containerd image store) in a devbox on lane C3's private ctrs engine |
| ctrs engine | that private engine |

| Suite | Result |
| --- | --- |
| `tests/client/run.py` with `tests/client/stream_cases.py`, 211 cases (80 of C1, 131 of C3) | Client 208 / 211, as recorded at the C3 integration: the three are a refusal, a Docker defect and a flaky oracle case. Engine and integrated results were not recorded per case; the engine differences found are E35 to E42. |
| `cargo test -p ctrs --test client_streams` | 7 / 0 |
| `tests/client/create_bodies.py` | 40 / 40: both clients send the same create request for each option set |
| Bounded memory, 512 MiB `cp` each way and 256 MiB of logs | peak RSS 10 to 11 MiB for `ctrs client` against both engines, 28 MiB for the Docker CLI |

### Lane C4 run

| Identity | Value |
| --- | --- |
| Source | `c6a6e0a` (lane `lane/c4-commands`), 2026-11-29, for the full four-cell run; the archive, login, logout, credential-store and plugin cases, `config.py` and the large-archive check ran again at `6dd5425` |
| `ctrs client` | a copy of `target/debug/ctrs` with a `ctrs-client` link beside it, sha256 `f6838377d499cabf8294bb5ba6753ce46011f9ac804d1c0e993e52311fbb0d2c` at `c6a6e0a`, `f30cc7febb5d17bfa8146d313b3a3e3b965014603960ef024e7e45f1de2610d1` at `6dd5425` |
| Docker CLI | 29.10.0, as above; buildx v0.39.0 release binary (sha256 `0190e4b9…`, the C2 pin) as the plugin |
| Reference engine | Docker Engine 29.5.2 (containerd image store), API 1.54, in the devbox `c4ref` (`bip` 10.250.0.1/16, pool 10.251.0.0/16 size 24) on lane C4's private ctrs engine, reached at `unix:///tmp/c4ref.sock` through `tests/client/relay.py` |
| ctrs engine | the same private engine (own `CTRS_DATA_DIR`, `CTRS_SOCKET`, `CTRS_STATE_DIR`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.47, guest `Image` `7d4cf91da6ddf710…`, initramfs `a03df925db0ade2b…` built at the lane base. It also hosts the devbox, so object counts differ (status **state**). |
| Registry | `registry:2` with htpasswd authentication in the devbox, published to `localhost:5055` for both engines, emptied before every registry cell |
| Credential helpers | stubs only (`osxkeychain`, `pass`, `secretservice`, `c4stub`); every cell's `PATH` is the stub directory and the system directories |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group c4`, 278 cases | Engine 205 pass, 69 differ, 4 state; Client 278 / 0; Integrated 209 pass, 69 engine gap, 0 fail |
| The same, archive, login, logout, credential-store and plugin cases at `6dd5425` | 47 cases: Client 47 / 0; Integrated 34 pass, 13 engine gap, 0 fail |
| `tests/client/run.py --group c1` with the C4 client | Client 80 / 0 (the engine cell differs more than C1's record because this engine hosts the devbox) |
| `tests/client/config.py` | 81 / 0: 75 compared with Docker CLI 29.10.0 and 6 declared differences, each checked; no secret in any output |
| `cargo test -p ctrs --test client_offline` | 11 / 0; `fixture_cases_match_the_pinned_docker_cli` now checks 72 cases (44 of them lane C4's) |
| Large archives, a 256 MiB image (reference and ctrs engine) | `save -o`, `save` to stdout, `load -i`, `export -o` and `import`: archives byte-identical to the Docker CLI's, content hashes verified after each round trip, peak RSS 10.8 to 11.2 MiB for `ctrs client` against 28.6 to 29.3 MiB for the Docker CLI. A SIGINT during `save -o` from the reference: `ctrs client` died by SIGINT and left no file; the Docker CLI exited 1 and left a 29.8 MB partial archive at the target. |

### C3 and C4 integration

The integration (`integrate/c4`, C4 merged onto `dd6fe0f`) ran the offline
suites only; no engine was started.

| Suite | Result |
| --- | --- |
| `cargo test -p ctrs` | 357 / 0: unit 334, `client_offline` 11, `client_streams` 7, `engine_stop` 1, `help` 4 |
| `tests/client/config.py` | 81 / 0 |
| `tests/client/plugins.py` | 21 / 0 |
| `tests/client/create_bodies.py` | 40 / 40 |
| `events` and `system events` against the Docker CLI on a fake engine | same exit status, stdout, stderr and `Accept` headers for templates, `json`, filters, `--since` and `--until` errors, `application/json-seq` and concatenated streams, a truncated stream and an interrupt (130). Docker pings the engine before it reports a bad `--since` or `--until`; `ctrs client` does not. |

### Lane C6 consolidation run

Lane C6 gave each shared client helper one owner (decisions.md,
2026-11-29, lane C6) and ran every client suite again.

| Identity | Value |
| --- | --- |
| Source | lane `lane/c6-client-consolidate`, `023c109` for the four-cell run; `41a807d` builds the same `target/debug/ctrs` |
| `ctrs client` | `target/debug/ctrs` with a `ctrs-client` link beside it, sha256 `e111b38b125d4fa8cbd21f11caa0c288911c24ed60c8b73ea8337409e9ee93d3` |
| Docker CLI | 29.10.0, as above; buildx v0.39.0 and Compose v5.5.0 release binaries (`0190e4b9…`, `6777710e…`) as plugins |
| Reference engine | Docker Engine 29.5.2 (containerd image store), API 1.54, in the devbox `c6ref` (`bip` 10.250.0.1/16, pool 10.251.0.0/16 size 24) on the lane's private ctrs engine, through `tests/client/relay.py` |
| ctrs engine | that private engine (own `CTRS_DATA_DIR`, `CTRS_SOCKET`, `CTRS_STATE_DIR`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.47, guest `Image` `97fbf7cea0fa869b…`, initramfs built at the lane base; it also hosts the devbox |
| Registry | `registry:2` with htpasswd authentication in the devbox, published to `localhost:27316`, emptied before every registry cell |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group all`, 489 cases | Client 485 / 4: `c3 run refused flag` (a refusal), `c3 pty raw mode restored after hangup` (the Docker defect), `c3 logs follow interrupted` (Docker exited 1 in its cancellation race; 130 in one of three reruns) and `c3 pty raw mode restored after force exit`, where the Docker CLI left the reference cell's terminal raw once and restored it in three reruns, as `ctrs client` did every time. Per lane: C1 80 / 0, C3 127 / 4, C4 278 / 0. Integrated 365 pass, 121 engine gap, 3 fail: the refusal, the Docker defect, and `info format json plugins`, where `{{json .Plugins}}` keeps the ctrs engine's key order (the template gap below) and the Docker CLI re-marshals `system.PluginsInfo`. The C4 cases reproduce lane C4's record exactly (engine 205 / 69 / 4, integrated 209 / 69 / 0). |
| `cargo test -p ctrs` | 365 / 0: unit 338, `client_offline` 12, `client_streams` 10, `engine_stop` 1, `help` 4 |
| `tests/client/config.py` | 102 / 0, with 21 new `create` and `run` pull cases (the client before C6 passed 2 of them) |
| `tests/client/plugins.py` | 21 / 0 |
| `tests/client/create_bodies.py` | 54 / 54, with 14 new size, CPU, blkio and reference cases |
| `tests/client/plugins_build.py installed-entrypoint` | passes on the `cargo xtask host` output; fails with the `ctrs-client` link missing or replaced by a copy |

### Lane C7 run

Lane C7 added the context commands, `container prune`, `search`, the device
options, compressed `cp` archives, terminal colors and Go 1.27's JSON
wording (decisions.md, 2026-11-29, lane C7), and ran every client suite
again. The four-cell client followed `currentContext`, which C7 reverted
before integration; no four-cell case sets `currentContext` (each cell's
configuration is made afresh), so the change does not touch these results,
and `config.py` was run again after the revert.

| Identity | Value |
| --- | --- |
| Source | lane `lane/c7-client-gaps`; the four-cell client was built at `8bd4772`, and the images and flaky cases ran again on `cdfc848` (the terminal tree view) |
| `ctrs client` | a copy of `target/debug/ctrs` with a `ctrs-client` link beside it, sha256 `d3cfd81b45030cd1d6e9e915fdae4cfc0754e4d389375490aa7a4c645e907963` at `8bd4772`, `bf05abe308596c9e3af3e62dbef5ded328d99ebecc45a8bfe473d3299c126568` at `cdfc848` |
| Docker CLI | 29.10.0, as above; buildx v0.39.0 release binary (`0190e4b9…`, the C2 pin) as the plugin |
| Reference engine | Docker Engine 29.5.2 (containerd image store), API 1.54, in the devbox `c7ref` (`examples/devbox` image, `--bip 10.250.0.1/16 --default-address-pool base=10.251.0.0/16,size=24`) on the lane's private ctrs engine, reached at `unix:///tmp/c7ref.sock` through `tests/client/relay.py` |
| ctrs engine | that private engine (own `CTRS_DATA_DIR`, `CTRS_SOCKET`, `CTRS_STATE_DIR` and `HOME` under the worktree's `.work/`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.47, guest `Image` `97fbf7cea0fa869b…`, initramfs `75e3cbeb53bca316…` built at the lane base; it also hosts the devbox |
| Registry | `registry:2` with htpasswd authentication in the devbox, published to `localhost:57212`, emptied before every registry cell |
| Fixtures | `alpine:3.22`, `busybox:1.37` and `registry:2` pulled from ECR Public and tagged on both engines; one live Docker Hub search per `search live` cell |
| Isolation | every client run under a `sandbox-exec` profile that denies `/var/run/docker.sock`, OrbStack's sockets and writes to `~/.docker`, `~/.local/share/ctrs` and the keychains; isolated `DOCKER_CONFIG` everywhere |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group all`, 512 cases | Client 509 / 3: `c3 logs follow interrupted` (Docker exited 1 in its cancellation race, as C6 recorded), `c3 pty raw mode restored after hangup` (the Docker defect) and `save several`, where the reference engine orders `manifest.json` entries differently from save to save (the Docker CLI got two orders in ten saves of the same images; the rerun passed). Per lane: C1 80 / 0, C3 129 / 2, C4 277 / 1, C7 23 / 0. Engine 375 pass, 125 differ, 12 identity or state. Integrated 386 pass, 122 engine gap, 4 fail: `info format json plugins` (the template gap below), the two Docker races above, and `c3 pty run resize`, where a TTY container's `stty` saw no terminal (E41) in the Docker CLI's ctrs cell, and in the rerun in the client's. The C4 cases reproduce lane C4's record exactly (engine 205 / 69 / 4, integrated 209 / 69 / 0). |
| The same at `cdfc848`, the images cases and the flaky ones (20) | Client 19 / 1 (`c3 logs follow interrupted` again); `save several` passed |
| `cargo test -p ctrs` | 376 / 0: unit 347, `client_offline` 13, `client_streams` 11, `engine_stop` 1, `help` 4 |
| `tests/client/config.py` | 244 / 0 (142 new), 19 of them declared differences, each checked (after the `currentContext` revert) |
| `cargo test -p ctrs --test client_offline` `fixture_cases_match_the_pinned_docker_cli` | 90 recorded cases (18 new: `search`, `container prune`) |
| `tests/client/plugins.py` | 21 / 0, with `TMPDIR` in the worktree's `.work/tmp` |
| `tests/client/create_bodies.py` | 73 / 73 (19 new) |
| `cargo xtask linux` | printed `target/linux/release/ctrs-client -> ctrs`; the link enters the native client in an `alpine:3.22` container |

### Lane C8 run

Lane C8 ran templates over Docker's Go types, added `image inspect
--platform`, logrus's lines, Go's gzip reader and `config.json` type
warnings, and named ctrs's plugin install steps (decisions.md, 2026-11-29,
lane C8), then ran every client suite again.

| Identity | Value |
| --- | --- |
| Source | lane `lane/c8-client-polish` at `5edca73` (`target/debug/ctrs` rebuilt at that head is the same file) |
| `ctrs client` | `target/debug/ctrs` with a `ctrs-client` link beside it, sha256 `2aa0f5bf859843a3c9ba5e3b2ca5c1ea41e9b25ee5961eca6fdd2ea8fbda8ca2` |
| Docker CLI | 29.10.0, as above; Homebrew's buildx 0.39.0 (`/opt/homebrew/lib/docker/cli-plugins`) as the plugin for the plugin credential cases |
| Reference engine | Docker Engine 29.5.2 (containerd image store), API 1.54, in the devbox `c8ref` (`examples/devbox` image on an ECR Public `alpine:3.23` of the same digest, `--bip 10.250.0.1/16 --default-address-pool base=10.251.0.0/16,size=24`) on the lane's private ctrs engine, reached at `unix:///tmp/c8ref.sock` through `tests/client/relay.py` |
| ctrs engine | that private engine (own `CTRS_DATA_DIR`, `CTRS_SOCKET`, `CTRS_STATE_DIR` and `HOME` under the worktree's `.work/`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.47, `cargo xtask host` and `cargo xtask guest` from the lane base (wire protocol 11), guest `Image` `97fbf7cea0fa869b…`, initramfs `e9c1d50f5aaebc7e…`; it also hosts the devbox |
| Registry | `registry:2` with htpasswd authentication on the ctrs engine, published on the Mac's `127.0.0.1:63746` and relayed to the same `localhost:63746` inside the devbox, emptied before every registry cell |
| Fixtures | `alpine:3.22`, `busybox:1.37` and `registry:2` pulled from ECR Public and tagged on both engines |
| Isolation | every client run under a `sandbox-exec` profile that denies `/var/run/docker.sock`, OrbStack's directory and sockets, `~/.docker`, `~/.local/share/ctrs` and keychain writes; isolated `DOCKER_CONFIG` everywhere |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group all`, 526 cases (481 without a registry, then the 45 registry cases) | Client 523 / 3: `info`, where the Docker CLI printed `Runtimes:` in Go's map order (`runc io.containerd.runc.v2`; three reruns printed the other order and passed, CTRS-98), and the two Docker oracle defects C7 recorded (`c3 logs follow interrupted`, `c3 pty raw mode restored after hangup`). Per lane: C1 79 / 1, C3 129 / 2, C4 278 / 0, C7 23 / 0, C8 14 / 0. Integrated 434 pass, 90 engine gap, 2 fail, the two Docker defects (C7: 386, 122, 4); `info format json plugins` is now an engine gap (ctrs's driver lists, E45), where both clients agree, not a failure |
| `tests/client/run.py --group c8`, 14 cases | Client 14 / 0; integrated 10 pass, 4 engine gap: `image inspect platform*` (API 1.47, E7) and `info structs` (E45) |
| `cargo test -p ctrs` | 385 / 0: unit 355, `client_offline` 14, `client_streams` 11, `engine_stop` 1, `help` 4 |
| `cargo test -p ctrs --test client_offline` `fixture_cases_match_the_pinned_docker_cli` | 131 recorded cases (41 new, on fake engines with ctrs's shape of the same objects, an error, bodies that break off, and API 1.54); `capture.sh` recorded the 90 old ones byte for byte again. The client at `cf217a6` matched 12 of the 41 |
| `tests/client/config.py` | 255 / 0 (11 new `config type *`, which the client at `cf217a6` failed all of), 19 of them declared differences, each checked |
| `tests/client/plugins.py` | 22 / 0 (1 new; the new and the changed case fail at `cf217a6`), with `TMPDIR` in a short `/tmp` directory: under this worktree's `.work/tmp` the `dial_stdio` socket path is 107 bytes, and `ctrs client` words the too-long path as Rust's `path must be shorter than SUN_LEN` where Docker says `connect: invalid argument` |
| `tests/client/create_bodies.py` | 73 / 73 |
| Corrupt gzip from `cp` | 42 gzip bodies (whole, cut, and corrupted at 30 places across compression levels) and 9 others against a fake engine: the Docker CLI's status, words and extracted bytes for all gzip and plain ones; bzip2 and zstd differ only in their decoders' words (intentional) |

### Lane C9 run

Lane C9 called the methods of Docker's Go types in templates, read
`config.json` keys as Go matches them, worded too-long socket paths as
Docker does, embedded the source revision in `--version` and compared
`info`'s `Runtimes:` keys as a set (decisions.md, 2026-11-29, lane C9),
then ran every client suite again.

| Identity | Value |
| --- | --- |
| Source | lane `lane/c9-client-templates` at `a4cb7d9` |
| `ctrs client` | `target/debug/ctrs` (`ctrs client version 0.0.0, build a4cb7d9`), sha256 `93a53d76bf82ec7cbc694bacb2e62653f21800a3b80d798425ed069c7b961ed8`, with a `ctrs-client` link beside it |
| Docker CLI | 29.10.0, as above; Homebrew's buildx 0.39.0 (`/opt/homebrew/lib/docker/cli-plugins`) for the plugin credential cases |
| Reference engine | Docker Engine 29.5.2 (containerd image store), API 1.54, in the devbox `c9ref` (`examples/devbox` image on an ECR Public `alpine:3.23` of the same digest, `--bip 10.250.0.1/16 --default-address-pool base=10.251.0.0/16,size=24`) on the lane's private ctrs engine, reached through `tests/client/relay.py` |
| ctrs engine | that private engine (own `CTRS_DATA_DIR`, `CTRS_SOCKET`, `CTRS_STATE_DIR`, `CTRS_GUEST_DIR` and `HOME` under the worktree's `.work/`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.47, `cargo xtask host` and `cargo xtask guest` from the lane base, guest `Image` `97fbf7cea0fa869b…`, initramfs `e9c1d50f5aaebc7e…`; it also hosts the devbox |
| Registry | `registry:2` with htpasswd authentication and no in-memory blob cache on the ctrs engine, published on the Mac's `127.0.0.1:41281` and relayed to the same `localhost:41281` inside the devbox, its storage emptied before every registry cell |
| Fixtures | `alpine:3.22`, `busybox:1.37` and `registry:2` pulled from ECR Public and tagged on both engines |
| Isolation | every run under a `sandbox-exec` profile that denies `/var/run/docker.sock`, OrbStack's directory and sockets, and writes to `~/.docker`, `~/.local/share/ctrs` and the keychains; isolated `DOCKER_CONFIG` everywhere |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group all`, 534 cases (8 new) | Client 533 / 1, the Docker oracle defect C7 recorded (`c3 pty raw mode restored after hangup`); `info` passed in every run, 15 of 15 alone (CTRS-98; the base harness failed 2 of 6, each on the order of `Runtimes:`). The first pass gave 525: five `buildx push *` cases ran without the `ctrs-client` link beside `target/debug/ctrs`, and `c3 cp archive to stdout`, `c3 stats stream interrupted` and `save several` broke in the relay or differed in the engine's `manifest.json` between two saves; with the link, all eight passed on a rerun. Per lane: C1 80 / 0, C3 130 / 1, C4 278 / 0, C7 23 / 0, C8 14 / 0, C9 8 / 0. Integrated 443 pass, 90 engine gap, 1 fail (that defect) |
| `tests/client/run.py --group c9`, 8 cases | All cells pass; the client at the base failed all 8 |
| `cargo test -p ctrs` | 391 / 0: unit 359, `client_offline` 16, `client_streams` 11, `engine_stop` 1, `help` 4 |
| `cargo test -p ctrs --test client_offline` `fixture_cases_match_the_pinned_docker_cli` | 158 recorded cases (27 new `c9-*` on `routes-c9.txt`, `routes.txt` and `routes-failing.txt`, which the client at the base failed 26 of); `socket_paths_too_long_fail_with_dockers_words` and `version_names_the_source_revision_as_dockers_git_commit` are new |
| `tests/client/config.py` | 269 / 0 (14 new `config keys *`, 11 of which fail at the base) |
| `tests/client/plugins.py` | 23 / 0 (1 new, `socket_path_limits`, which fails at the base), with `TMPDIR` under this worktree's `.work/tmp` |
| `tests/client/create_bodies.py` | 73 / 73 |

### Lane C10 run

Lane C10 made `ctrs client` follow `currentContext` (CTRS-118) and added
`manifest` over the engine's HTTPS client (CTRS-96) (decisions.md,
2026-11-29, lane C10), then ran every client suite again.

| Identity | Value |
| --- | --- |
| Source | lane `lane/c10-context-manifest`: `9c69373` for the whole four-cell run; `cd406d9` (store files synced, typed transport errors) for the C10 group again, `manifest_auth.py`, `config.py`, `plugins.py` and `cargo test`. Both were built before the lane's rebase onto main's `a312a2b`, as `4106a57` and `26045bb`, which `--version` names; the rebase changed no code |
| `ctrs client` | `target/debug/ctrs` with a `ctrs-client` link beside it; sha256 `184c20e4b656cee7…` at `9c69373`, `eb82b3aac11bb31f…` at `cd406d9` |
| Docker CLI | 29.10.0, as above; Homebrew's buildx 0.39.0 as the plugin for the plugin credential cases |
| Reference engine | Docker Engine 29.5.2 (containerd image store), API 1.54, in the devbox `c10ref` (`examples/devbox` image on an ECR Public `alpine:3.23` of the same digest, `--bip 10.250.0.1/16 --default-address-pool base=10.251.0.0/16,size=24`) on the lane's private ctrs engine, reached at `unix:///tmp/c10ref.sock` through `tests/client/relay.py` |
| ctrs engine | that private engine (own `CTRS_DATA_DIR`, `CTRS_SOCKET`, `CTRS_STATE_DIR` and `HOME` under the worktree's `.work/`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.47, `cargo xtask host` and `cargo xtask guest` at `9c69373` (main's D17 engine changes included), guest `Image` `97fbf7cea0fa869b…`, initramfs `d5f1cde93deee4ae…`; it also hosts the devbox |
| Registries | `registry:2` with htpasswd authentication on the ctrs engine: plain HTTP on the Mac's `127.0.0.1:55110`, relayed to the same `localhost:55110` inside the devbox, and TLS with a self-signed certificate for `localhost` on `127.0.0.1:55111`; both emptied before every registry cell, then refilled by `registry_seed.py` for the manifest cases |
| Fixtures | `alpine:3.22`, `busybox:1.37` and `registry:2` pulled from ECR Public and tagged on both engines |
| Isolation | an isolated `DOCKER_CONFIG` and `HOME` for every cell and setup step; the owner's `~/.docker`, whose `currentContext` is `orbstack`, was never read |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group all`, 596 cases (62 new, group c10) | Client 595 / 1, the Docker oracle defect C7 recorded (`c3 pty raw mode restored after hangup`). Integrated 510 pass, 84 engine gap, 2 fail: that defect and `c3 logs follow interrupted`, Docker's cancellation race. `stats all streaming table` first failed in the integrated cell (the two clients drew different distinct frames while the busy engine's PID counts moved) and was an engine gap, both clients agreeing, in three reruns. Lane C12 found the cause in the harness: `stats -a` on the ctrs engine lists the devbox and registries the run hosts there, whose PID counts move with the reference engine's work; the case now compares its own containers' rows (CTRS-151, decisions.md). Without C10's 62 cases: client 533 / 1, integrated 448 / 84 / 2 (C9: 443 / 90 / 1) |
| C10's 62 four-cell cases | 62 / 62 in every cell at `9c69373` and again at `cd406d9`; the client at `eafd336` (main, the lane's base) failed all 62 |
| `tests/client/manifest_auth.py` | 20 / 20, request by request; the client at `eafd336` failed all 20 |
| `tests/client/config.py` | 271 / 0 (2 new), 14 of them declared differences, each checked (C7's five `currentContext` and `context use` differences now compare equal); at `eafd336`, 6 of the 18 `currentContext` and `context use` cases fail |
| `tests/client/plugins.py` | 24 / 24 (`current_context` new, failing at `eafd336`) |
| `cargo test -p ctrs -p ctrs-image` | 476 / 0: ctrs unit 372, `client_offline` 16, `client_streams` 11, `engine_stop` 1, `help` 4, ctrs-image 72; `client_offline`'s `contexts_resolve_from_the_selected_config_directory` fails at the base |

### Lane C11 run

Lane C11 made a new login fall back to a client-side login when the
engine gives no answer (CTRS-145), made `run.py --plugins` refuse a
missing `ctrs-client` link (CTRS-146), and ran the owner-project trial on
Linux and an engine lifecycle trial
([owner-project trial](#owner-project-trial); decisions.md, 2026-11-29,
lane C11). Then it ran every client suite again.

| Identity | Value |
| --- | --- |
| Source | lane `lane/c11-linux-trial`: `f568459` for the four-cell run, `config.py`, `plugins.py` and `manifest_auth.py`; the client code is `46b9898`'s, which later commits changed only in tests and a refactor (`0f7b5b3`) |
| `ctrs client` | `target/release/ctrs` of `cargo xtask host` at `ac6c333`, with its `ctrs-client` link, sha256 `dfabdc606de5d730b3cc260a07718d34599b2a98a1977f42ff9847f408510879` |
| Docker CLI | 29.10.0 (Homebrew), as above; buildx 0.39.0 from the pinned release for the plugin credential cases |
| Reference engine | Docker Engine 29.5.2, API 1.54, in the devbox `c11ref` (`examples/devbox` on ECR Public's `alpine:3.23` of the same digest, `--bip 10.250.0.1/16 --default-address-pool base=10.251.0.0/16,size=24`), reached at `unix://$HOME/.s/c11ref.sock` through `tests/client/relay.py` |
| ctrs engine | the lane's private engine (own data root, state, socket and home under the worktree's `.work/`), `CTRS_CPUS=8`, `CTRS_MEMORY_MIB=12288`, API 1.47, guest `Image` `97fbf7cea0fa869b…` and initramfs `d5f1cde93deee4ae…` built at the base; it also hosts the devbox |
| Registries | `registry:2` with htpasswd authentication on a network the devbox joins: plain HTTP on the Mac's `127.0.0.1:55210` and TLS with a self-signed certificate on `127.0.0.1:55211`, both relayed to the same addresses inside the devbox; emptied and restarted before every registry cell |
| Fixtures | `alpine:3.22`, `busybox:1.37` and `registry:2` from ECR Public, tagged on both engines |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group all`, 596 cases | Client 594 / 2: C7's Docker oracle defect (`c3 pty raw mode restored after hangup`) and `buildx push selected config`, which the relative `--plugins` this run was given broke for both clients alike (fixed in `f5c9a38`; the six plugin cases again: client 6 / 6, that case passing in every cell). Integrated 509 pass, 85 engine gap, 2 fail, the same two. Engine 499 pass, 12 identity, 85 differ |
| `tests/client/login_fallback.py` (new) | Linux 18 / 18 in five runs, where the client at the base failed 17 (the one it passed is the stored-credential login, which does not fall back); macOS 4 / 4 with the 14 that need Go to trust a test CA skipped |
| `tests/client/manifest_auth.py` | 20 / 20 |
| `tests/client/config.py` | 271 / 0 |
| `tests/client/plugins.py` | 24 / 24 |
| `tests/client/test_run.py` (new) | 3 / 3; at the base the two refusal tests fail |
| `cargo test -p ctrs` | unit 372, `client_offline` 17 (`login_without_an_engine_answer_asks_the_registry_itself` fails at the base), `client_streams` 11, `engine_stop` 1, `help` 4; all pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |

### Lane C12 run

Lane C12 closed client tickets against the pinned CLI (decisions.md,
2026-11-29, lane C12): registry requests through HTTP, HTTPS and SOCKS5
proxies (CTRS-149), a registry's certificate directory (CTRS-148),
plugins in `info` and `--help` (CTRS-64), `version` and `info` typed as
the CLI's own types (CTRS-143), alias targets and `detachKeys`
(CTRS-144), typed values in `len`, `printf` and the comparisons
(CTRS-142), Go's `x509` words wherever webpki checks a certificate
(CTRS-150, in part), the `stats all streaming table` flake (CTRS-151, a
harness cause) and plugin hooks (CTRS-65). CTRS-67 waits on the owner.

| Identity | Value |
| --- | --- |
| Source | lane `lane/c12-client`: `f411336` for the whole four-cell run; `a303b0a` (hooks, the gate fixes and the Linux findings since) for groups `c10` and `c12`, the plugin and terminal cases again, and every other suite |
| `ctrs client` | `target/debug/ctrs` with its `ctrs-client` link; sha256 `8062a9440f7da9b1…` at `f411336`, `8fe73ecc8e66acd9…` at `a303b0a`. On Linux, the same source built for `aarch64-unknown-linux-musl` with rust-lld |
| Docker CLI | 29.10.0 (Homebrew), as above; buildx 0.39.0 (Homebrew) for the plugin cases. On Linux, Docker's static release `docker-29.10.0.tgz` for aarch64 (sha256 `6e5159e8b5615e0c…`, build `fdd4b8e`) |
| Reference engine | Docker Engine 29.5.2, API 1.54, in the devbox `c12ref` (`examples/devbox` on ECR Public's `alpine:3.23` of the same digest, `--bip 10.250.0.1/16 --default-address-pool base=10.251.0.0/16,size=24`), reached at `unix://$HOME/.s/c12ref.sock` through `tests/client/relay.py` |
| ctrs engine | the lane's private engine (own data root, state, socket and home under the worktree's `.work/`), `CTRS_CPUS=8`, `CTRS_MEMORY_MIB=12288`, API 1.47, `cargo xtask host` and `cargo xtask guest` at the base `cd45d0b`, the kernel and data-disk template of the main checkout's `guest/out`; it also hosts the devbox |
| Registries | `registry:2` with htpasswd authentication on a network the devbox joins: plain HTTP on the Mac's `127.0.0.1:55310` and TLS with a self-signed certificate on `127.0.0.1:55311`, both relayed to the same addresses inside the devbox; emptied and restarted before every registry cell |
| Linux harnesses | `alpine:3.22` containers on the lane's engine, as root, with Alpine's `python3` and `openssl`, the Linux Docker CLI and `ctrs client`; `certs_d.py` writes the container's own `/etc/docker/certs.d` |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group all`, 604 cases (8 new, group `c12`) | Client 603 / 1, C7's Docker oracle defect (`c3 pty raw mode restored after hangup`); integrated 537 pass, 66 engine gap, 1 fail (that defect); engine 538 pass, 66 not. `stats all streaming table` passed in every cell (C11: client 594 / 2, integrated 509 / 85 / 2) |
| `run.py --group c12` | client 8 / 8; integrated 7 pass and 1 engine gap (E48); the client at the base failed 6 |
| `run.py --group c10`, at `a303b0a` | 62 / 62 in every cell |
| Plugin and terminal cases again, at `a303b0a` (`--select 'buildx\|compose\|plugin\|pty'`, 27 cases) | client 26 / 1 (C7's Docker defect); integrated 24 pass, 2 engine gap, 1 fail (the same defect) |
| `tests/client/proxy.py` (new) | macOS 32 / 32, Linux 32 / 32; the client at the base matched 4 on macOS and none on Linux |
| `tests/client/certs_d.py` (new, Linux) | 32 / 32; the client at the base matched 6 |
| `tests/client/login_fallback.py` | Linux 18 / 18; macOS 4 / 4, 14 skipped |
| `tests/client/manifest_auth.py` (macOS) | 20 / 20 |
| `tests/client/config.py` | 283 / 283 (12 new; 10 fail at the base) |
| `tests/client/plugins.py` | 27 / 27 (`info_lists_plugins`, `help_lists_plugins` and `hooks` new; all three fail at the base) |
| `tests/client/test_run.py` | 4 / 4 (`keep_rows` new) |
| `cargo test -p ctrs -p ctrs-image` | all pass: ctrs unit 383, `client_offline` 17 (its fixture test with 14 new `c12-*` recorded cases, 11 of which the client at the base fails), `client_streams` 11, `engine_stop` 1, `help` 4, ctrs-image 79 |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |

### Lane C13 run

Lane C13 made `ctrs client` reach `tcp://` engines with Docker's TLS
options and `ssh://` engines through Docker's connection helper
(CTRS-67), gave plugin hooks Docker's flag values, a CN-only certificate
Go's words and templates the rest of `fmt` (CTRS-173), and made
`manifest_auth.py` run on Linux (CTRS-174) (decisions.md, 2026-11-29,
lane C13).

| Identity | Value |
| --- | --- |
| Source | lane `lane/c13-transports`: `a49a302` (the release binary, sha256 `bf085611d5af0915…`) for the TLS and ssh runs of groups `c1` and `c3`; `fd7da8f` (`a786291358c72abc…`) for the reruns, the plain TCP run, the full Unix run and every other suite; `e3c313f` (the standards gate's fixes: a TLS stream whose lock a panic poisoned is not used again, `transports.py` bounds its waits) for `transports.py`, `cargo test` and clippy again |
| `ctrs client` | `target/release/ctrs` of `cargo xtask host` with its `ctrs-client` link; on Linux, the same source built for `aarch64-unknown-linux-musl` with rust-lld |
| Docker CLI | 29.10.0 (Homebrew), as above; on Linux and as the stock remote `docker` over ssh, Docker's static release `docker-29.10.0.tgz` for aarch64 (sha256 `6e5159e8b5615e0c…`) |
| Reference engine | Docker Engine 29.5.2, API 1.54, in the devbox `c13ref` (`examples/devbox` on ECR Public's `alpine:3.23` of the same digest, with `openssh-server`, `--bip 10.250.0.1/16 --default-address-pool base=10.251.0.0/16,size=24`), reached at `unix://…/.work/r.sock` through `tests/client/relay.py` |
| ctrs engine | the lane's private engine (data root, state, socket and home under the worktree's `.work/`), `CTRS_CPUS=6`, `CTRS_MEMORY_MIB=8192`, API 1.47, `cargo xtask guest` and `cargo xtask host` in the lane, the kernel and data-disk template of the main checkout's `guest/out`; it also hosts the devbox and the registries |
| TCP and TLS endpoints | each engine on loopback: plain TCP through `relay.py` (the reference's devbox port, the ctrs socket), and mutual TLS through `tests/client/tlsrelay` (Go's `crypto/tls`, a throwaway CA, client certificates required); both clients take `DOCKER_TLS_VERIFY=1` and `DOCKER_CERT_PATH` |
| ssh endpoint | `sshd` in the devbox, published on `127.0.0.1`; the user `docker` runs the stock Docker CLI 29.10.0 as `docker`, the user `ctrs` runs `ctrs client`; the reference is `ssh://c13ssh/var/run/docker.sock`, the ctrs engine `ssh://c13ssh/run/ctrs-engine.sock` (its socket mounted into the devbox). Both clients run an `ssh` wrapper on `PATH` that names a private configuration and key under `.work/` (the alias `c13ssh`, the remote user by cell: the Docker CLI's cells log in as `docker`, `ctrs client`'s as `ctrs`); nothing reads `~/.ssh` |
| Registries | `registry:2` with htpasswd authentication on a network the devbox joins: plain HTTP on the Mac's `127.0.0.1:55410` and TLS with a self-signed certificate for `localhost` on `127.0.0.1:55411` (a CA-signed one for the first full run, below), both relayed to the same addresses inside the devbox, emptied and restarted before every registry cell |

| Suite | Result |
| --- | --- |
| `tests/client/transports.py` (new: TCP, TLS and ssh without an engine) | 91 / 91; the client at the base matches 1 (`tls on a unix socket ignores them`) |
| `run.py --group c1` over mutual TLS (`DOCKER_TLS_VERIFY`, `DOCKER_CERT_PATH`), at `a49a302` | client 80 / 80; integrated 54 pass, 26 engine gap, 0 fail |
| `run.py --group c3` over mutual TLS, at `a49a302` | client 127 / 131; integrated 124 pass, 2 engine gap, 5 fail. Three cases found `received plaintext buffer full` on large streams (fixed in `03f8fcb`); `c3 pty raw mode restored after hangup` is C7's Docker oracle defect, `c3 logs follow interrupted` C3's (Docker races its own cancellation and here printed `read tcp …: use of closed network connection`) |
| The same five cases again at `fd7da8f` (`--select 'large\|follow interrupted'`) | client 4 / 5 (the oracle race); `c3 run large stdout integrity`, `c3 cp large out bounded`, `c3 cp large in bounded` and `c3 logs large bounded` pass in every cell, the client's peak RSS 10 to 11 MiB against Docker's 29 MiB (limit 64) |
| `run.py --group c1` over plain TCP, at `fd7da8f` | client 80 / 80; integrated 53 pass, 27 engine gap, 0 fail (`ps filter status` differs from the TLS run: the engine's own containers after its restart) |
| `run.py --group c1` over ssh, at `a49a302` | client 80 / 80; integrated 54 pass, 26 engine gap, 0 fail |
| `run.py --group c3` over ssh, at `a49a302`, stopped after 117 of 131 cases | client 115 / 117; integrated 112 pass, 2 engine gap, 3 fail. On the ctrs engine, reached through its socket mounted into the devbox, both clients failed alike: a `run -i` container never saw stdin's end (`c3 run stdin binary integrity`), and during the 512 MiB `cp` cases sshd started resetting connections and the engine stopped answering `exec` and `kill` (it had to be killed; a follow-up). `c3 cp large out bounded` from the reference passed byte for byte but the client's process tree peaked at 245 MiB (limit 64; Docker's 28 MiB): that is `ssh`'s own: OpenSSH 10.5 holds about the whole stream when its reader is slower than the link, 228 to 247 MiB for 256 MiB through a pipe or a socket pair alike and whatever the read size (measured against the devbox's sshd), and `wait4` counts it for ctrs, which reaps its `ssh`, but not for the Docker CLI, which exits with its `ssh` unreaped (its 156 MiB on the ctrs engine is a connection Go reaped after an error). A harness follow-up: bound the client's own memory, not its helper's |
| `run.py --group all` over Unix sockets, registries and plugins, at `fd7da8f` | 604 cases: client 601 / 604; integrated 540 pass, 61 engine gap, 3 fail. Two are the Docker oracle defects above (`c3 logs follow interrupted`, `c3 pty raw mode restored after hangup`). The third, `manifest inspect tls untrusted`, was this run's setup: its TLS registry served a leaf signed by an untrusted CA where the harness specifies a self-signed certificate, and Security.framework refused that chain with a code Go words as `x509: “localhost” certificate is not trusted`, the difference C12 left unmapped |
| `run.py --group c10` again with the registry's self-signed certificate, at `fd7da8f` | 62 / 62 in every cell, `manifest inspect tls untrusted` included |
| `client_offline` `fixture_cases_match_the_pinned_docker_cli` | nine new `c13-printf-*` cases (`%+v`, `%#v` of whole objects, struct verbs, bad-verb internals, `*`, `%E`, `%G`, `#`, `%p`), all failing at the base |
| `tests/client/plugins.py` | 28 / 28 (`hook_flag_defaults` new, 80 command paths; `hooks` gains two runs whose client cannot be made; both fail at the base) |
| `tests/client/config.py` | 293 / 293 (ten new; the base fails 13: the four refusals that now compare with Docker and nine new cases) |
| `tests/client/manifest_auth.py` | Linux 20 / 20, where the base stops in its first setup (CTRS-174); macOS 20 / 20 |
| `tests/client/proxy.py` | Linux 33 / 33, macOS 33 / 33 (`https through a proxy to a registry that answers neither TLS nor HTTP` new) |
| `tests/client/certs_d.py` (Linux) | 33 / 33 (`certificate naming the host only in its common name` new, failing at `a49a302`) |
| `tests/client/test_run.py` | 4 / 4 |
| `cargo test -p ctrs -p ctrs-image` | 514 passed, 0 failed, in seven test binaries |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |

### Release 08ce635 run

The whole four-cell suite once more at the commit released as
`release-08ce635d85ab475cfb0889ab20c61c4cee310272`, as the last confidence
check before ctrs becomes the owner's Docker. The lane measured only: it
changed no source, ran only the two suites below, and reran just the cases
that failed.

| Identity | Value |
| --- | --- |
| Source | `08ce635` (lane `lane/c-fourcell-08ce635`), 2026-11-30 03:26 to 03:44 UTC for the four-cell run |
| `ctrs client` | `target/release/ctrs` of `cargo xtask host` with its `ctrs-client` link, sha256 `f01ba761cd9c6223693e2f62ad52969c9aa5c21eca144bb5eb9da4b10c5e861f` |
| Docker CLI | 29.10.0 (Homebrew, `/opt/homebrew/bin/docker`), sha256 `cd9e0b149e447af504421ac7117044d8e17d695d66846a5c4df1312c417c22a3`; buildx 0.39.0 (Homebrew) as the plugin for the plugin cases |
| Reference engine | Docker Engine 29.5.2 (Alpine 3.23 devbox image built in the lane, containerd image store), API 1.54, in the devbox `c14ref` (`--bip 10.250.0.1/16 --default-address-pool base=10.251.0.0/16,size=24`), reached at `unix://$HOME/.s/c14ref.sock` through `tests/client/relay.py` and a second relay in the devbox in front of `/var/run/docker.sock` |
| ctrs engine | the lane's private engine (data root, state, socket and home under the worktree's `.work/`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.54, `cargo xtask host` and `cargo xtask guest` at `08ce635`, and the kernel `Image` and data-disk template copied from the main checkout's `guest/out` (`cargo xtask kernel` and `disk` need a Docker engine, and the only engines here are this private one and the owner's, which the lane leaves alone); it also hosts the devbox, the registries and the managed builder, so object counts differ (status **state**) |
| Registries | `registry:2` with htpasswd authentication on a network the devbox joins: plain HTTP on the Mac's `127.0.0.1:55510` and TLS with a self-signed certificate for `localhost` on `127.0.0.1:55511`, both relayed to the same addresses inside the devbox, emptied and restarted before every registry cell and refilled by `registry_seed.py` for the manifest cases |
| Fixtures | `alpine:3.22`, `busybox:1.37` and `registry:2` from Docker Hub, on both engines |

| Suite | Result |
| --- | --- |
| `tests/client/run.py --group all`, 604 cases | client 603 / 604; integrated 555 pass, 45 engine gap, 4 fail; engine 544 pass, 12 identity, 48 differ. The client's one failure is C7's Docker oracle defect, `c3 pty raw mode restored after hangup`. Of the four integrated failures, two passed in every cell when only those four cases ran again (`--select` on them): `c3 logs follow interrupted`, C3's Docker cancellation race, and `c3 pty raw mode restored after force exit`, where the Docker CLI left the terminal raw after its third signal on the ctrs engine once, C7's terminal-restore defect class in the CLI's own force-exit path rather than anything the engine prints. `c3 pty raw mode restored after hangup` failed again, as C7 records. `load platform` failed again as the clients' disagreement on the ctrs engine: the engine refuses `load --platform` (CTRS-194) and the Docker CLI reports that refusal where `ctrs client` reports `broken pipe` (CTRS-199). The rerun's own totals: client 3 / 4, engine 3 pass and 1 differs, integrated 2 pass and 2 fail |
| `cargo test -p ctrs --test client_offline` | 17 passed, 0 failed |

## Clean install

`tests/client/clean_install.py` (lane C5a) installs `ctrs`, its
`ctrs-client` link and the pinned Compose and buildx into a fresh, empty
home with the steps of [docs/install.md](install.md#installing-the-client-plugins),
then drives a workflow through the installed `ctrs client` alone and checks
every effect through the Engine API. Candidates get only `HOME`, `PATH`,
`TMPDIR` and `LANG`, and find the engine at the default
`~/.local/share/ctrs/run/docker.sock`. A failing `docker` sentinel is first
on `PATH` and beside the installed `ctrs`. The harness's docstring gives
the whole contract.

| Identity | macOS | Linux |
| --- | --- | --- |
| Source | `e6ad2dd` (the harness as of `51889f0`), run 2026-11-29 09:59 UTC | the same, run 10:02 UTC |
| Platform | macOS 27.2 (Darwin 27.2.0), Apple silicon | Linux 6.18.58 aarch64 (the ctrs guest kernel), native arm64, no Rosetta |
| `ctrs` | `cargo xtask host`, sha256 `3c5cf16a58ad55617bbb88efb15e72698433ed07152cf5346958258755fc0164` | `cargo xtask linux` (arm64), sha256 `3b32d49f834f5568e16d7301a51d06d168d700a6826a3a7a20f095d37f498b3e`; `ctrs-init` `661da8cff188c4bd334c2ca96f71215782591ac4bfb42b7f25b6cb76fa389096` |
| `docker-compose` v5.5.0 | `docker-compose-darwin-aarch64`, `6777710e5a5db5709e5f4b5985844e74b73cc1a6123e3a6690b6ababf2deaf51` | `docker-compose-linux-aarch64`, `ff42489f5a9b879d5d117c5ffea6defc27390b3286da8ad52cbc9c6ab5df590e` |
| `docker-buildx` v0.39.0 | `buildx-v0.39.0.darwin-arm64`, `0190e4b9c85510974290f9a597e86c4d8200be782aeaa3df7d756ab4423d6b2d` | `buildx-v0.39.0.linux-arm64`, `722cdcdfdd6f3fb943fa1ba75102d057feb18ba72aab93b1b0a8cf2b2b48a25f` |
| Engine | a private ctrs engine on a fresh data root, started from a copy installed as docs/install.md says (`CTRS_GUEST_DIR` holding `Image` `97fbf7cea0fa869b…`, `initramfs.cpio` `5db0e0c9e77a2c1d…` and `data.img`), `CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`, API 1.47 | the Linux `ctrs daemon` as root, on a fresh data root, in a privileged `alpine:3.22` container on the macOS engine, with only `python3`, `curl` and `strace` added; the harness found no file named `docker`, `dockerd`, `containerd`, `docker-init` or `docker-proxy` and no `/var/run/docker.sock`. Client, plugins and engine are all Linux there. |
| Fixtures | `alpine:3.22` and `registry:2` from ECR Public; `registry:2` with htpasswd authentication, published on `127.0.0.1` and named `localhost:PORT`; the stub credential helper `docker-credential-cistub`, named by `credsStore` | the same |
| Docker absent | every candidate under a `sandbox-exec` profile, below | every candidate under `strace -f`, below |

| Step | What the harness checks | macOS | Linux |
| --- | --- | --- | --- |
| engine | `version` as `ctrs client` and as `ctrs-client` from `PATH`, and `info`, agree with the Engine API's `/version` | pass | pass |
| pull | `pull` of both fixtures; each is in the engine with its tag | pass | pass |
| run-and-ps | `run --rm` exits 3 with its stdout and stderr apart; `run -d` prints the ID of a running container; `ps --filter --format` lists it | pass | pass |
| exec | output; exit 5; 256 KiB through `exec -i`, read back through the archive API | pass | pass |
| lifecycle | `stop -t 1` (exit 137), `start`, `restart`, `kill -s KILL` then `wait` printing 137, `start`; `exec -w -e` | pass | pass |
| bind-mount | `run -v HOSTDIR:/mnt` reads a host file and writes one back | pass | pass |
| logs | `logs` equals the API's logs after four starts; `logs --tail 1 -t` | pass | pass |
| cp | a 1 MiB file and a nested directory in, a file and a directory out; digests equal | pass | pass |
| build | the first `ctrs client build` on the fresh engine and configuration: the `default` builder and `docker` driver, the image runs, and no builder instance is made | pass | pass |
| buildx-build | `buildx build --load`; the image runs | pass | pass |
| compose-up | `compose up --build --wait` of two services: a built `web` with a healthcheck and a named volume, a `worker` that waits for it to be healthy, both on a project network; the API shows both running, `web` healthy, the volume, the network, the file in the volume, the built image and the worker's logs | pass | pass |
| compose-ps-logs | `compose ps --format`, `logs worker`, `logs`, `exec -T` and `run --rm -T --no-deps` | pass | pass |
| compose-down | `compose down -v` leaves no container, volume or network of the project | pass | pass |
| registry | `create`, `cp` of the htpasswd file and `start` of the registry; `login --password-stdin` stores through the helper and nowhere else (not `config.json`, not the output); `tag`, `push` (the registry lists the tag), `rmi`, `pull`, and the image runs | pass | pass |
| buildx-push | `buildx build --push` with the stored credentials: buildx asks the helper, the registry lists the tag, and the pulled image runs | pass | **engine gap**: the push fails inside the Linux engine's builder (`dial tcp [::1]:PORT: connection refused`), ticket 2 below |
| logout | the helper's entry is erased, and the helper was asked to store, get and erase | pass | pass |
| save-load | `save -o`, `rmi`, `load -i` (`Loaded image: …`), the image runs; `save` to stdout | pass | pass |
| network | `create` prints the ID, `connect`, `inspect --format`, `ls --filter`, `disconnect`, `rm` | pass | pass |
| volume | `create`, a write and a read through two containers, `ls`, `inspect`, `rm` | pass | pass |
| interrupt-build | SIGINT to the client during a `RUN`: exit 130, no process of the build left, no image tagged | pass | pass |
| interrupt-logs | SIGINT during `logs -f`: exit 130, the container still running | pass | pass |
| remove | `rm -f` prints both names, `rmi`; all gone | pass | pass |
| | | **22 / 22** | **21 / 22** |

Each platform's run is the first on a fresh engine. An earlier Linux run,
right after the macOS one, failed `pull` once more: ECR Public answered
`registry:2`'s manifest with 429 (`Rate exceeded`), which the client
reported with the registry's words; the run above, a minute later, did not.

Provenance. On macOS the profile refuses every exec except the installed
`ctrs`, the two installed plugins, the helper and the sentinels (with
`/bin/bash` allowed only as their interpreter), every other executable named
`docker`, connections to `/var/run/docker.sock` and OrbStack's sockets, and
reads and writes of the user's `~/.docker`, `~/.orbstack`,
`~/.local/share/ctrs` and keychains. The kernel enforces it on every exec,
which is the proof; its reports, read with `log stream`, are the record,
and the kernel drops some of them. In the recorded run it reported all 65
launches but 6 of the 9 helper runs the helper logged itself, and fewer
plugin runs than the Linux trace shows for the same workflow. A control
program allowed in a copy of the profile got the sentinel for `docker` on
`PATH`, exit 126 for `/usr/local/bin/docker` (OrbStack's),
`/opt/homebrew/bin/docker` and `/usr/bin/true`, and `EPERM` connecting to
both Docker sockets and reading `~/.docker/config.json`; the audit failed
on each kind, though the kernel reported one of the four refused execs. On
Linux the trace is complete, and it must hold every launch and as many
helper runs as the helper logged.

| Recorded exec | macOS (kernel reports) | Linux (strace) |
| --- | --- | --- |
| installed `ctrs`, started by the harness | 65 | 64 (one fewer: buildx-push stopped at its failed push) |
| `docker-compose`, run by `ctrs` | 5 | 14 |
| `docker-buildx`, run by `ctrs` | 2 | 10 |
| `docker-buildx`, run by `docker-compose` | 3 | 3 |
| `docker-credential-cistub`, run by `ctrs` / by `docker-buildx` | 5 / 1 (the helper logged 9) | 7 / 0 (the helper logged 7) |
| refused or absent | `/usr/bin/git`, refused 3 times: buildx records the build context's commit when the context is in a git repository, as the scratch directory is, and warns when it cannot | the helper's name looked up in the two `PATH` directories before its own (`ENOENT`, 14) |
| anything else, any `docker`, a sentinel call | none | none |

Engine tickets (both found by this harness; not client defects):

1. macOS engine: a default-driver build's `--push` to a registry published
   on `127.0.0.1:PORT` dials the builder's own loopback and fails
   (`dial tcp 127.0.0.1:PORT: connect: connection refused`); the same push to
   `localhost:PORT` works, because the managed builder maps `localhost` to the
   host gateway. Docker Engine pushes from the host, where `127.0.0.1` reaches
   the published port. Docker CLI 29.10.0 with buildx v0.39.0 fails the same
   way on ctrs. The harness names the registry `localhost:PORT`, as
   `tests/compat-buildx.sh` does.
2. Linux engine: the same push to `localhost:PORT` fails. The builder
   container's `/etc/hosts` lists `127.0.0.1 localhost` and `::1 localhost`
   before the `172.18.0.1 localhost` the engine adds, and BuildKit dials its
   own loopback.

Client startup and peak memory, without an engine: `clean_install.py
measure` runs each command 30 times, interleaved, against
`tests/client/fake_engine.py`, which answers from fixtures at once, so the
figures are the client process's own and say nothing about an engine. Wall
time is from spawn to exit; CPU is user plus system time from `wait4`; peak
RSS is `wait4`'s on macOS and `time -f %M`'s on Linux, where a child of the
measuring Python is charged Python's own peak. The macOS host was busy with
other engines (`perf-gate-ready` refused, load average about 5), so its
wall times are an upper bound; a second run at load average 6 agreed within
1.4 ms. The Linux figures come from the guest VM under the macOS engine
(load average 0.0 inside it), not from a bare Linux host, and have no
Docker CLI beside them, since that image holds none.

| Command | macOS wall median / p90 | macOS CPU | macOS peak RSS | Docker CLI 29.10.0, macOS wall / CPU / RSS | Linux wall median / p90 | Linux CPU | Linux peak RSS |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `--version` | 11.4 / 13.1 ms | 5.1 ms | 7.5 MiB | 16.4 ms / 14.4 ms / 27.9 MiB | 1.6 / 2.2 ms | 0.7 ms | 1.8 MiB |
| `version` | 11.4 / 13.7 ms | 5.0 ms | 8.3 MiB | 18.5 ms / 15.4 ms / 28.6 MiB | 3.0 / 4.3 ms | 1.2 ms | 2.8 MiB |
| `ps -a` | 11.4 / 13.9 ms | 5.4 ms | 8.8 MiB | 18.6 ms / 15.8 ms / 31.0 MiB | 3.7 / 4.5 ms | 1.6 ms | 3.3 MiB |
| `images` | 10.8 / 13.7 ms | 5.0 ms | 8.4 MiB | 17.9 ms / 15.5 ms / 28.8 MiB | 3.6 / 4.6 ms | 1.6 ms | 3.2 MiB |
| `inspect web` | 10.9 / 13.2 ms | 5.1 ms | 8.2 MiB | 17.9 ms / 15.0 ms / 28.7 MiB | 3.3 / 4.0 ms | 1.5 ms | 2.8 MiB |

## Owner-project trial

`tests/client/trial/trial.py` (lane C5b, [README](../tests/client/trial/README.md))
runs the Docker commands two of the owner's projects use themselves, behind
a `docker` shim on a private `PATH`. It runs them once through `ctrs client`
on a private ctrs engine (the ctrs cell) and once through the Docker CLI on
the reference engine (the reference cell). It compares each step's exit
status and its facts: image config, tags and layer count through the Engine
API, saved archives, built binaries and output. The owner limited the trial
to kache and bctl. The runner's docstring gives the whole contract.

| Identity | Value |
| --- | --- |
| Source | `5d65999` (lane `lane/c5b-project-trial`, base `f666757`), run 2026-11-29 13:24 UTC on fresh build caches |
| `ctrs client` | `target/release/ctrs` from `cargo xtask host` at the base, with its `ctrs-client` link, sha256 `11f3c217ea166bc8b5848a448bb52e23495f53602cc4839d226e941f4bccbfd5` |
| Docker CLI | 29.10.0 (Homebrew), sha256 `cd9e0b149e447af504421ac7117044d8e17d695d66846a5c4df1312c417c22a3` |
| Plugins, both cells | Compose v5.5.0 and buildx v0.39.0 darwin-arm64 release binaries at the pinned digests, in each cell's own `DOCKER_CONFIG/cli-plugins` |
| ctrs engine | a private engine (own data root, state, socket and home under the worktree's `.work/`), `CTRS_CPUS=6`, `CTRS_MEMORY_MIB=8192`, API 1.47, guest `Image` `97fbf7cea0fa869b…` and initramfs `8fd09932bf5a4596…` (`cargo xtask guest` at the base) |
| Reference engine | Docker Engine 29.5.2, API 1.54, containerd snapshotter, in the devbox `c5bref` on that ctrs engine, which mounts the trial directory at its own path; reached at `~/.s/c5bref.sock` through `tests/client/relay.py` |
| Projects | kache `29d42b811f94`, bctl `1f441d185903`, each cloned with `git clone --local` once per cell |
| Isolation | every step under a `sandbox-exec` profile that refuses every executable named `docker` except the cell's own, every `docker-credential-*` helper, `/var/run/docker.sock` and OrbStack's sockets, the user's `~/.docker`, `~/.orbstack` and `~/.local/share/ctrs`, and keychain writes. Checked before the run: from the ctrs cell, `/opt/homebrew/bin/docker` exits 126 and reading `~/.docker/config.json` fails with `Operation not permitted`. No step's output holds a refusal. |

### kache

kache's CI (`ci.yml`, job `linux-musl`) builds its builder image with buildx
and `load: true`, then runs make targets in it with the checkout bound at
`/kache`. The trial runs that path with a smaller in-image target.

| Step | Command | ctrs cell | Reference cell | Comparison |
| --- | --- | --- | --- | --- |
| image | `buildx build --platform linux/arm64 --load --iidfile … --metadata-file … --tag kache-builder:aarch64-unknown-linux-musl --file Dockerfile .` | exit 0 in 68.4 s; 15 layers, `Cmd ["/bin/sh"]`, `WorkingDir /`, the Dockerfile's 8 `Env`; the iidfile names the tagged image; metadata keys `buildx.build.provenance`, `buildx.build.ref`, `containerimage.descriptor`, `containerimage.digest`, `image.name` | exit 0 in 88.5 s; the same | `Variant` is `""` on ctrs and absent on Docker |
| init | `run --rm --init IMAGE sh -c 'cat /proc/1/comm; …'` | `docker-init`, and the shell is not PID 1; 8.2 s | the same; 0.5 s | same |
| make-build | `run --rm --init -e CI -v "$PWD:/kache" -w /kache IMAGE sh -ec 'make build'` | exit 2: `musl-cargo: unknown build mode: dev` | the same | same |
| smoke | the same `run` with `musl-cargo build -p kache --bin kache --bin kache-engine` in `test` mode, then `target/debug/kache --version` | exit 0 in 42.1 s: `kache 2.0.0-rc.2`; both binaries aarch64 ELF in the clone | exit 0 in 39.1 s; the same | same |

Verdict: kache's image build and in-image Rust build work end to end through
`ctrs client`, with the result Docker gives. The one differing fact does not
change the workflow. The 8.2 s `init` is the first container of the
freshly built image: the engine logged `container create` 8 s after the
build ended. That is most likely ctrs preparing the image's root filesystem
on first use, which Docker's containerd store does during `--load`. The
build and first run took 76.6 s together on ctrs and 89.0 s on Docker. Wall
time is recorded, not compared.

Interrupting `smoke` (at `c19218e`: SIGINT to the step's process group 8 s
into the build, SIGKILL 15 s later) behaved the same in both cells. Neither
client had exited when SIGKILL came, because `docker-init` passes the
interrupt only to `sh`, which waits for cargo. Each engine's container ran
to the end and was removed by `--rm`.

`make build` fails in kache's own image on both engines. The Makefile passes
`MUSL_BUILD_MODE=dev`, and the image's `musl-cargo` accepts `static`, `test`,
`driver` and `release-static`. That is a kache defect. Not run, because of
their size: CI's in-image `make test`, `make cc-oracle` and `make e2e`
(kache's AGENTS.md estimates about 12 minutes for `make check` and 8 more
for the oracle cohort). `smoke` builds the same crate through the same
`musl-cargo` path.

### kache on Linux

Lane C11 ran the same kache steps with both cells on arm64 Linux. The
ctrs cell ran where no Docker program or socket exists, so each cell ran
on its own Linux host and the ctrs run compared with the reference run's
results ([README](../tests/client/trial/README.md#run-it-on-arm64-linux)).

| Identity | Value |
| --- | --- |
| Source | harness at `48ef4ee` (lane `lane/c11-linux-trial`), binaries at the base `0ad5314`, run 2026-11-29 14:48 to 14:54 UTC on fresh build caches |
| `ctrs client` | the Linux `ctrs` of `cargo xtask linux`, with its `ctrs-client` link, sha256 `c794c9e02a944a4d8eac55f5af67dfa4d1905d2b8188b11ced70e8d763ec6cff` |
| Docker CLI | 29.10.0 for linux-aarch64 from Docker's static release (build `fdd4b8e`, the Homebrew CLI's commit), sha256 `9e043c9fae2e739e8f51032e1513f6c9958cd3d8206f6e9bd72834e65144f441` |
| Plugins, both cells | Compose v5.5.0 and buildx v0.39.0 linux-arm64 at the pinned digests |
| ctrs engine | the Linux `ctrs daemon` as root in a privileged `alpine:3.22` container with its data root on a volume, Linux 6.18.58 aarch64; `plugins_build.docker_on_linux()` found nothing there |
| Reference engine | Docker Engine 29.5.2, API 1.54, in a devbox, with the Docker CLI beside it, so its bind mounts are its own disk's |
| Host of both | the lane's private macOS ctrs engine, `CTRS_CPUS=8`, `CTRS_MEMORY_MIB=12288`, guest `Image` `97fbf7cea0fa869b…`, initramfs `d5f1cde93deee4ae…`; native arm64, no emulation |
| Project | kache `29d42b811f94`, a depth-1 repository of that commit made from a `git clone --local` of `~/repos/kache`, cloned once per cell |

| Step | ctrs cell | Reference cell | Comparison |
| --- | --- | --- | --- |
| image | exit 0 in 62.6 s; 15 layers, `Cmd ["/bin/sh"]`, `WorkingDir /`, the 8 `Env`; the iidfile names the tagged image; the same five metadata keys | exit 0 in 82.9 s; the same | `Variant` is `""` on ctrs and absent on Docker (CTRS-75) |
| init | `docker-init`, and the shell is not PID 1; 4.8 s | the same; 1.4 s | same |
| make-build | exit 2: `musl-cargo: unknown build mode: dev` | the same | same |
| smoke | exit 0 in 27.9 s: `kache 2.0.0-rc.2`; both binaries aarch64 ELF in the clone | exit 0 in 35.6 s; the same | same |

Verdict: on Linux, as on macOS, kache's image build and in-image Rust
build work through `ctrs client` with Docker's result, and the one
differing fact is CTRS-75's.

### Engine lifecycle

trial.py's `lifecycle` project (lane C11) runs C5's restart and
persistence cases through the client. It leaves containers under every
restart policy, a named volume holding a file, a network with a fixed
address, a published port, a Compose project with `restart:
unless-stopped`, and three client streams (`logs -f`, `wait`, `events`),
then has the engine stopped, started and restarted by each cell's own
`--engine-control` command and compares the containers' states through
the Engine API and the client's words throughout.

| Identity | Value |
| --- | --- |
| Source | harness at `82a5d56`, run 2026-11-29 15:44 to 15:48 UTC, the third run of each cell; the earlier two at `f568459` gave the same comparison |
| Linux ctrs cell | the Linux `ctrs` of `cargo xtask linux` at `46b9898`, sha256 `fe096ddc40be6699ba85deb5f8b72c83c5340e4f60ea3ccdb1b85c6655638003`, in the Linux host above with `tini` as PID 1; `ctrs engine stop`, `start` and `restart` |
| macOS ctrs cell | `target/release/ctrs` of `cargo xtask host` at `ac6c333`, sha256 `dfabdc606de5d730b3cc260a07718d34599b2a98a1977f42ff9847f408510879`, under the trial's sandbox, on a private engine of its own (`CTRS_CPUS=4`, `CTRS_MEMORY_MIB=4096`), started and controlled by `ctrs engine` |
| Reference cell | the Linux Docker CLI 29.10.0 beside Docker Engine 29.5.2 in the devbox; `tests/client/trial/dockerd-control` stops dockerd with SIGTERM, waits for it to exit and starts it again inside the running devbox. One reference run serves both ctrs cells: Docker's words do not depend on the client's platform once paths are normalized |

| Phase | What the steps check | Reference | Linux ctrs | macOS ctrs |
| --- | --- | --- | --- | --- |
| setup | `always`, `unless-stopped` (with the network, its fixed address, the volume and the port), `unless-stopped` then `stop`, `on-failure:3` exiting 7 on SIGTERM, `no`, a created and an exited (3) container; `compose up -d --wait` | all as made | same | same |
| streams across the stop | `logs -f lc-always`, `wait lc-no`, `events --filter container=lc-always` | `logs -f` ends 0 after the line; `wait` prints 0; `events` prints `kill`, `stop`, `die` and ends 0 | **engine gap E47**: `events` prints `die`, then `unexpected EOF`, exit 1 | same as Linux |
| engine down | `ps`, `run`, `logs`, `info --format`, `version --format`, `compose ps` | exit 1: `failed to connect to the docker API at unix://SOCKET; check if the path is correct and if the daemon is running: dial unix SOCKET: connect: no such file or directory`, after an empty line for `info` and `version` | same: ctrs removes its socket when it stops, as dockerd does | same |
| | `buildx ls` | exit 0: `default*` with status `error`, and `Cannot load builder default: …` | same | same |
| | `login -u … --password-stdin 127.0.0.1:9` | the client-side login: the logrus line, then `Get "https://127.0.0.1:9/v2/": dial tcp 127.0.0.1:9: connect: connection refused`, exit 1 | same (CTRS-145) | same |
| after start, after 10 s, after restart | each container's state, exit code, restart count and policy | `always`, both running `unless-stopped`, Compose's app and `on-failure:3` running; `no` exited 0; the stopped `unless-stopped` exited 0; created and exited (3) kept; every `RestartCount` 0 | **engine gap E46**: `on-failure:3` stays exited 7; the rest the same | same as Linux |
| | the volume's file, the subnet, the fixed address, `port`, `logs`, `compose ps`, the labelled volume and network, `events` since before the stop | `kept`; `10.252.71.0/24`; `10.252.71.10`; `8080/tcp -> 127.0.0.1:47181`; one `started` line per start (2, then 3); `app running`; both listed; only the `start` after the engine came back | same | same |
| cleanup | `compose down -v`, `rm -f`, `volume rm`, `network rm`, `rmi` | exit 0 | same | same |

No macOS step's output held a sandbox refusal. Not compared, as no
reference does the same: macOS sleep and wake, the VM's boot, the
`ctrs engine` command itself (a stop took 0.6 to 1.0 s on the ctrs
engines and 2.1 s on dockerd, a start 0.1 to 0.5 s on all three), a
client meeting an engine that is
still starting (every engine control returns only once the socket
answers), and an engine that crashes rather than stops. Running `ctrs
engine` in a container needs a PID 1 that reaps: `ctrs engine start`
leaves the daemon to PID 1, and `ctrs engine stop` waits out its 150 s
for a daemon that exited but was never reaped (ticketed).

### bctl

bctl builds its images with `images/build.sh IMAGE`: `docker build -q
--platform linux/arm64` with three named build contexts (`guest` and
`guest-control` directories, and `tinyland` as the remote git repository
`https://github.com/laputa-systems/tinyland.git#4796621b…`), then `docker
save` into `.work/images`.

| Step | Command | ctrs cell | Reference cell | Comparison |
| --- | --- | --- | --- | --- |
| build-tinyland | `sh images/build.sh ref-alpine-tinyland` | exit 1: the Dockerfile's `cargo build` exits 101 | the same | same |
| build-chromium | `sh images/build.sh ref-alpine-chromium` | exit 1: its `git clone` exits 128 | the same | same |
| run, check, contents | `run --rm bctl/ref-alpine-chromium:latest`, with `check`, and with `--entrypoint /bin/sh` | exit 125: `Unable to find image …`, then `pull access denied for bctl/ref-alpine-chromium` | the same | same |
| load | `rmi`, `load -i .work/images/ref-alpine-chromium.tar`, `run … check` | exit 1: `No such image: bctl/ref-alpine-chromium:latest` | the same | same |

Verdict: at this revision bctl's image workflow stops at the project's own
build steps on both engines, so `run`, `save` and `load` of a bctl image are
not exercised. Both builds failed in the same step on both engines, and
everything before it ran on both. That covers the three named contexts with
Tinyland's git checkout copied into the build, the owner's
`oci.17166969.xyz/owned-tools` image, the parallel stages and the apk and
rustup installs. Neither failure is Docker's. The first is bctl's, and the
second is in the `owned-tools` image bctl copies from:

- `ref-alpine-tinyland` (and `ref-scratch-chromium`, whose Dockerfile has
  the same `cargo build` line, not built here): the
  pinned Tinyland declares a dependency from the `mycrates` registry, and
  the Dockerfile runs `cargo build --manifest-path /tinyland/Cargo.toml` from
  `/src`, so cargo reads bctl's `guest/.cargo/config.toml`, which names no
  such registry (`registry index was not found in any configuration:
  mycrates`). The last three Tinyland pins, back to `bfca11ce`
  (2026-11-18), all need it. `hydrogen` builds Tinyland from `/tinyland`
  instead.
- `ref-alpine-chromium`: the `git` that `owned-tools` installs in
  `/opt/laputa/bin` has no `git-remote-https` helper (`git: 'remote-https'
  is not a git command`), so its clone of `libudev-zero` fails.

`ref-alpine-chromium` stands in for the run, check, contents and load steps
because `ref-alpine-tinyland` cannot build. `hydrogen` is not runnable here:
`images/build.sh` refuses it without `BCTL_BROWSER_ARCHIVE`, a chromium-build
Chromium archive with its `.sha256` and `.acceptance.json`.

### Differences

| Difference | Class | Ticket |
| --- | --- | --- |
| `GET /images/NAME/json` has `"Variant": ""` for an image without a variant, where Docker omits the key; `crates/ctrs/src/daemon/api.rs` writes it unconditionally. Both clients' `image inspect` print it against ctrs; `--format '{{.Variant}}'` prints the same empty line on both engines. | ctrs engine gap (E8) | CTRS-75 |
| Errors begin `ctrs client:` and name `ctrs client run --help` where Docker writes `docker`. | intentional (`run.py`'s declared name normalization, which the trial applies) | none |
| At engine start, an `on-failure` container that the engine's own stop left with a non-zero exit stays exited; Docker starts it again (macOS and Linux engines). | ctrs engine gap (E46) | to file |
| At engine stop, `events` gets only `die` for a container the stop ends, and the stream breaks off (`unexpected EOF`, exit 1); Docker sends `kill`, `stop`, `die` and ends the stream (macOS and Linux engines). | ctrs engine gap (E47) | to file |

The trial found no client gap and no Docker reference defect, and lane
C11's Linux and lifecycle runs found none either; the lifecycle run found
the engine gaps E46 and E47. One environment difference: the reference engine runs inside the ctrs VM, so
its bind mount of the kache clone goes through the same virtiofs share as
the ctrs cell's. The reference cell checks Docker's engine behavior, not
Docker Desktop's file sharing. Neither project uses Compose, so the trial
did not exercise the hosted Compose plugin. The
[clean install](#clean-install) and lane C2 runs cover it. Every build went
through the hosted buildx: kache's `buildx build`, and bctl's `docker
build`, which buildx serves.

## Global options, endpoint and configuration

The precedence is recorded in [decisions.md](decisions.md) (2026-11-28,
`ctrs client` endpoint, config and API-version precedence).

| Item | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `-H`, `--host` with `unix://` | verified | verified | verified | every case; a second `-H` fails with 125 (unit test) |
| `-H` with `tcp://`, or no scheme | verified | verified | verified | Docker's `ParseHost` and `ParseTCPAddr` (`tcp://` is `tcp://localhost:2375`, a missing port is 2375, a path is the requests' base path), moby's `Host` header and words for a refused port, an unknown host, a bad port and a broken exchange (lane C13, CTRS-67); `transports.py` `tcp *`; four-cell runs of groups `c1` and `c3` over mutual TLS ([lane C13 run](#lane-c13-run)) |
| `-H` with `ssh://` | verified | verified | verified | Docker's connection helper: `ssh [-l USER] [-p PORT] -o ConnectTimeout=30 -T -- HOST 'docker [--host=unix://PATH] system dial-stdio'`, quoted as mvdan's `syntax.Quote` quotes it, in a session of its own with the client's environment, one command per connection as Docker's transport makes them; the user's ssh configuration and keys are ssh's own. A command that ends before answering fails with Docker's `command [ssh …] has exited with exit status N, make sure the URL is valid, and Docker 18.09 or later is installed on the remote host: stderr=…`, a missing `ssh` with `exec: "ssh": executable file not found in $PATH`, and a URL with a password, query, fragment or no host with Docker's `ssh host connection is not valid: invalid SSH URL: …` (lane C13); `transports.py` `ssh *` (argv, session and invocations compared), four-cell runs of groups `c1` and `c3` over ssh to a remote stock Docker CLI and a remote `ctrs client` |
| `-H` with `fd://` or `npipe://` | — | refused | refused | `ctrs client: fd:// endpoints are not supported, only unix://, tcp:// and ssh:// (…)`; the Docker CLI on Unix fails on them each its own way (`unable to parse docker host`, `protocol not available`, or a TCP dial of the descriptor's number) |
| `-H` with an unknown scheme | verified | verified | verified | case `bad host` |
| A Unix socket path at or past the platform's `sun_path` (104 bytes on macOS, 108 on Linux) | — | verified | — | past it, every command that makes the API client fails with `Failed to initialize: unix socket path "…" is too long` before printing anything (go-connections' check, after `DOCKER_CUSTOM_HEADERS` and before `DOCKER_API_VERSION`); at it, the dial fails as Go's does: `connect: invalid argument` for `system dial-stdio`, `Cannot connect to the Docker daemon` for the others (lane C9, CTRS-129); `client_offline` `socket_paths_too_long_fail_with_dockers_words`, `plugins.py` `socket_path_limits` |
| `-c`, `--context` naming a local Unix context | engine gap | verified | engine gap | case `context flag`; the gap is ctrs's container order |
| `DOCKER_CONTEXT` | engine gap | verified | engine gap | case `context env` |
| `DOCKER_HOST` | — | verified | — | offline; it wins over `DOCKER_CONTEXT`, as in Docker |
| `--context` together with `-H` | verified | verified | verified | case `host and context` |
| A context that does not exist | verified | verified | verified | case `context missing` |
| No selector and no `currentContext`: the ctrs socket | — | intentional | intentional | offline; Docker uses `/var/run/docker.sock` |
| `currentContext` in `config.json` | — | verified | — | selects the endpoint after `DOCKER_CONTEXT`, as `resolveContextName` does (owner decision, CTRS-118, lane C10): a context another tool chose, such as OrbStack's `"currentContext": "orbstack"`, sends a plain `ctrs client` command to that engine, as it does `docker`; `default` and `""` are the default context, and a name with no context fails with Docker's `context not found`. Plugins get no `DOCKER_HOST` then and read the context themselves, as under Docker. `config.py` `currentContext *` (11 cases), `plugins.py` `current_context`, `default_endpoint`, offline `contexts_resolve_from_the_selected_config_directory` |
| `--config`, `DOCKER_CONFIG` | — | verified | verified | offline, and every cell uses `DOCKER_CONFIG` |
| API negotiation (`HEAD /_ping`, then the lower version) | identity | verified | verified | case `version negotiated api`; offline negotiation tests |
| `DOCKER_API_VERSION` at or below the server | verified | verified | verified | case `version DOCKER_API_VERSION` (1.44) |
| `DOCKER_API_VERSION` above the server | identity | verified | verified | lowered to the server's, as Docker 29.10 does |
| A malformed `DOCKER_API_VERSION` | verified | verified | verified | case `bad api version` |
| A server below API 1.40 | — | verified | — | offline; not negotiated, requests go to `/v1.57`, as in Docker |
| `HttpHeaders` in `config.json`, `DOCKER_CUSTOM_HEADERS` | — | partial | — | offline, request headers matched against Docker on a fake engine; quoted CSV fields in the variable are refused |
| `psFormat`, `imagesFormat` in `config.json` | — | unqualified | — | offline test of the precedence only |
| Key names in `config.json` and `DOCKER_AUTH_CONFIG` | — | verified | — | matched as `encoding/json` matches a struct's fields: the JSON name exactly, else under Unicode case folding (`PSFORMAT`, `pſFormat`; `ps_format` is no match); every member applies in document order, so the last of `psFormat` and `PSFORMAT` wins, `null` keeps a string and clears a map, and members of a map field (`auths`, `Auths`, a repeated `HttpHeaders`) add to one map, a misfit element reading as its zero value. A write to `auths`, `credsStore` or `currentContext` replaces every member that decodes into that field with one member of its JSON name, so a `logout` also removes credentials held under `AUTHS` (lane C9, CTRS-130); `config.py` `config keys *` (14 cases) |
| A malformed `config.json` | — | verified | — | warned and ignored with Go 1.27's `json/v2` wording, read as a decoder reads it (data after the value ignored, only space is no error, a byte-order mark is an error); `config.py` `config syntax *` |
| A `config.json` value of the wrong JSON kind | — | verified | — | warned with Go's `cannot unmarshal … into Go struct field ConfigFile.PATH of type T` for the first one (a repeated member included), keys matched as above, that field left as it was and the rest used, every `auth` then undecoded (lane C8); `config.py` `config type *` (11 cases). A `config.json` that is a directory warns `read PATH: is a directory` |
| An `auths` entry whose `auth` Go's base64 or `decodeAuth` refuses | — | verified | — | warned with `decodeAuth`'s error and sent raw, as Docker sends it; `config.py` `config auth *`. With several bad entries Docker's map order picks the one reported; `ctrs client` reports the first by key |
| `-D`, `--debug`, `DEBUG` | verified | verified | verified | logrus's debug lines (`[hijack] End of stdout`, `End of stdin`, `collecting stats for container`), in its plain form, also on a terminal; a `DEBUG` in the environment is debug mode for `info` (lane C8); four-cell `debug run`, `debug run stdin`, `debug stats missing`, offline `debug_mode_comes_from_the_flag_or_the_environment` |
| `-l`, `--log-level` | verified | verified | verified | Docker's levels and error; `-D` raises the level after it (lane C8); four-cell `log level debug run`, `log level fatal stats missing`, `cases.txt` `log-level-*` |
| `--tls`, `--tlsverify`, `--tlscacert`, `--tlscert`, `--tlskey`, `DOCKER_TLS`, `DOCKER_TLS_VERIFY`, `DOCKER_CERT_PATH` | verified | verified | verified | Docker's rules (lane C13, CTRS-67): TLS is on with `--tls` (default: any `DOCKER_TLS`), with `--tlsverify` given at all, or with verification on (default: any `DOCKER_TLS_VERIFY`, `0` included); the files are `DOCKER_CERT_PATH`, else `DOCKER_CONFIG`, else `~/.docker` (`--config` does not move them), a default certificate or key that does not exist left out and the CA always read, for any host, so a missing `ca.pem` fails even a Unix socket; a TCP host then uses the CA alone as its roots (the platform's without one), the certificate and key as its identity, and no TLS at all without files unless verification is off. Failures read as Docker's: the files' `open …`, `ca.pem seems invalid`, `tls.X509KeyPair`'s words, an encrypted key, an unknown authority, a name mismatch, a server's alert and moby's client-authentication hint for `bad certificate` and `handshake failure`, `server gave HTTP response to HTTPS client`, `first record does not look like a TLS handshake`, and dockerd's `Client sent an HTTP request to an HTTPS server.`; `transports.py` `tls *` (51 cases against Go TLS listeners) |
| A stored context's TLS material and `SkipTLSVerify` | verified | verified | verified | read from the context store as `LoadTLSData` reads it, the `--tls*` flags ignored, as in Docker; `transports.py` `context *`, the four-cell TLS runs' `c1ctx` |
| `-v`, `--version` | — | intentional | intentional | prints `ctrs client version VERSION, build REVISION`, Docker's form with ctrs's name and version; REVISION is `git rev-parse --short HEAD` at build time (`crates/ctrs/build.rs`), as Docker's `GITCOMMIT`, and also fills `{{.Client.GitCommit}}` and `version`'s `Git commit:` |
| Unknown global option | verified | verified | verified | case `unknown global flag` (125) |
| `--` before the command | identity | verified | verified | case `double dash` |
| A closed stdout | — | unqualified | — | dies by SIGPIPE, as a Go program does |
| Streaming responses with no idle deadline | — | verified | — | offline: fragmented and chunked bodies, truncated and malformed answers, missing and refused sockets |

## Commands

| Command and options | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `--help`, `help`, no command | — | intentional | intentional | lists the native commands and names the ones not implemented; no command prints help on stderr and exits 0, as in Docker |
| `COMMAND --help`, `-h`, `help COMMAND` for the commands below | verified | verified | verified | 10 `help` cases; `-h` prints Docker's deprecation line |
| `image inspect --help` | engine gap | verified | engine gap | ctrs's API 1.47 hides `--platform` (1.49), and both clients hide it |
| `help PLUGIN`, `--help PLUGIN` | — | verified | — | offline `help_names_plugins_and_hides_hidden_commands`; runs the plugin with the original arguments |
| `version` | identity | verified | verified | client section: intentional, it describes `ctrs client` (platform `ctrs`, its version, no Go version, commit or build time); server section compared |
| `version -f`, `--format` (templates, `json`) | identity | verified | verified | cases `version format server`, `version format json server`; a bad template exits 64 |
| `info` | identity | verified | verified | server section compared; client section intentional (identity) and lists no plugins (CTRS-64) |
| `info -f`, `--format` | identity, engine gap | verified | verified, engine gap | over Docker's `system.Info` (lane C8): `{{json .Plugins}}` in Docker's key order on ctrs's alphabetical answer (the integrated `info format json plugins` case passes since C8; the engine cell differs by ctrs's driver lists, E45); an engine error or an answer that breaks off is printed and the template runs over an empty `system.Info`, exit 0, as in Docker (`cases.txt` `info-format-engine-error`, `info-format-cut`) |
| `system info` | — | verified | — | alias; help case |
| `ps` | verified | verified | verified | |
| `ps -a`, `--no-trunc`, `-n`, `--format table`, `--format json`, `--format raw` | engine gap | verified | engine gap | E1, container order |
| `ps -q`, `-l`, `--filter` (`label`, `status`, `name`) | verified | verified | verified | |
| `ps -s`, `--size` | engine gap | verified | engine gap | E4, sizes |
| `ps` argument, flag, int and filter errors | verified | verified | verified | exits 1 and 125 as Docker |
| `ps --format` unknown field | verified | verified | verified | checked before the request, as Docker does |
| `container ls`, `list`, `ps` | engine gap | verified | engine gap | E1 |
| `images` (tree view) | engine gap | verified | engine gap | E2, E3, E9 |
| `images` on a terminal | — | verified | — | the legend, colors (and `NO_COLOR`), the in-use chip and the columns fitted to the width, as `printImageTree` draws them (lane C7); `config.py` `images tree on a terminal *` at 120, 100, 50, 30 and unknown columns |
| `images -a`, `--digests`, `--no-trunc`, `--tree`, `REPOSITORY`, `--format`, `--format json`, `-f reference=` | engine gap | verified | engine gap | E2, E3, E9 |
| `images -q`, argument and `--tree` conflicts | verified | verified | verified | |
| `image ls`, `list` | verified | verified | verified | |
| `inspect` (indented JSON) | engine gap | verified | engine gap | E8, key order and fields |
| `inspect -f` templates | verified | verified | verified | fields, `index`, `json`, missing `Health`; see the template gaps below |
| `inspect --format json`, `-s` | engine gap | verified | engine gap | E8, E4 |
| `inspect` of an image, several objects, missing objects, `--type` | verified, E3 | verified | verified, engine gap | E3 for `RepoTags` |
| `container inspect` | verified | verified | verified | |
| `image inspect` | verified | verified | verified | |
| `image inspect` of a missing image | engine gap | verified | engine gap | E6 |
| `image inspect --platform` | engine gap | verified | engine gap | sent as the OCI platform's JSON from API 1.49 (lane C8); on ctrs's API 1.47 both clients refuse with `"--platform" requires API version 1.49`, an empty value included (E7); four-cell `image inspect platform*`, `cases.txt` `image-inspect-platform*` at API 1.47 and 1.54 |
| Unknown command | verified | verified | verified | plugin lookup first (C2) |
| The commands of lane C3 | | | | the next section |
| `container prune`: `--filter`, `-f`, the prompt, `pruneFilters` | engine gap | verified | engine gap | ctrs reports `Total reclaimed space: 0B` where Docker counts the container's layer (E43); `cases.txt` `container-prune*` (Docker's answers on the fake engine), four-cell `container prune *` with label-restricted effect probes |
| `search`: `--filter`, `--format` (table, `json`, templates), `--limit`, `--no-trunc`, the `is-automated` warning, the term's registry credentials | verified | verified | verified | `cases.txt` `search*`, `config.py` `search *` (the `X-Registry-Auth` each client sends), one live Docker Hub query per cell |
| `manifest` | verified | verified | verified | lane C10; see [Manifest lists](#manifest-lists-lane-c10) |
| `plugin`, `checkpoint`, `swarm`, `node`, `service`, `stack`, `secret`, `config` | — | not implemented | not implemented | |
| The commands of lane C4 | | | | [Commands (lane C4)](#commands-lane-c4) |

## Commands (lane C3)

Cases are in `tests/client/stream_cases.py` (four cells, run by
`tests/client/run.py`), with the offline stream cases of
`cargo test -p ctrs --test client_streams` and the create requests of
`tests/client/create_bodies.py` (both clients against a fake engine). A
case's effect counts with its output: Docker CLI commands before and after
it report container state, logs and files; a copy compares the local tree
it leaves; a terminal case compares the PTY transcript and whether the
terminal came back as it was; large streams record the client's peak RSS.
Lane C3 recorded the client cell only, so this table has no engine or
integrated column; the last column names the engine differences it found.
The behavior is recorded in [decisions.md](decisions.md) (2026-11-28,
`ctrs client` runs containers and carries their streams).

| Command and options | Client | Engine differences | Evidence and notes |
| --- | --- | --- | --- |
| `COMMAND --help` for the commands below | verified | | 17 `c3 help *` cases; the text is Docker's for a Linux engine, where Docker without an engine shows every flag |
| `run`, `container run`: exit statuses 125, 126 and 127, `--rm`, `-d`, `-a`, `-i`, `-t`, `--name`, arguments after the image | verified | E36, E42 | `c3 run *` |
| `run` and `create` options: environment, identity, ports, volumes and mounts, resources, security, namespaces, networks, health, restart, logging, platform and `--pull`, with Docker's value checks before any request (125) | verified | E37 | `create_bodies.py` (54 option sets and image references: sizes with exponents and suffix errors, CPUs as fractions and exponents, IDs, digests, a short `sha256:` name), `c3 run publish expose and volumes`, `c3 run resources`; proxies come from `config.json`; `--platform` defaults to `DOCKER_DEFAULT_PLATFORM`, as the CLI's flag does |
| `--gpus`, `--blkio-weight-device`, `--device-read-bps`, `--device-read-iops`, `--device-write-bps`, `--device-write-iops`, CDI device names | verified | | sent as Docker sends them, with its validators' errors (lane C7); `create_bodies.py` 17 option sets; `c3 run refused flag` now runs `--gpus all` |
| `--use-api-socket` | refused | | status 125, nothing sent: it bind-mounts the engine host's fixed `/var/run/docker.sock`, another engine's socket on a ctrs engine, and copies every stored credential into the container; `client_offline` `use_api_socket_is_refused_before_any_request` |
| Options a Linux engine cannot take: `--cpu-count`, `--cpu-percent`, `--io-maxbandwidth`, `--io-maxiops`, `--umask` below API 1.56, `start --checkpoint` | verified | | fail as Docker fails them; `--kernel-memory` and `--disable-content-trust` print Docker's notice and are ignored |
| Pulls made by `run` and `create`: credentials from `auths`, `credsStore`, `credHelpers`, the platform's helper and `DOCKER_AUTH_CONFIG`, `--pull always`, `--platform`, `DOCKER_DEFAULT_PLATFORM`, `-q`, the progress on stderr | verified | | `config.py` `create *` and `run *` (21 cases, Docker CLI 29.10.0 on a fake engine, stub helpers): the same `X-Registry-Auth`, pull and create queries, helper calls and output; the pull is `pull`'s own path (lane C6, CTRS-95) |
| `create`, `container create` | verified | E37 | `c3 create *` |
| `start`, `container start`: `-a`, `-i`, several and missing containers | verified | | `c3 start *`, `c3 create then start -a`, `c3 pty start -ai` |
| `stop`, `restart`: `-t`, deprecated `--time`, `-s` | verified | E35 | `c3 stop *`, `c3 restart` |
| `kill`: `-s`, a bad signal, several and missing containers | verified | E42 | `c3 kill *` |
| `wait`: several and missing containers | verified | | `c3 wait several` |
| `rm`, `container rm`, `remove`: `-f`, `-v`, running and missing containers | verified | E42 | `c3 rm *`, `c3 container remove alias` |
| `exec`: `-i`, `-t`, `-d`, `-e`, `-w`, `-u`, exit statuses, a missing executable, a stopped container, arguments after the command | verified | E36 | `c3 exec *`; 255 when the exec's inspect cannot connect |
| `attach`: until the container exits, a stopped container, stdin, `--sig-proxy` | verified | | `c3 attach *` |
| `logs`: `-f`, `-n`, `--tail`, `-t`, `--since`, `--until`, both streams, a TTY container | verified | E39 | `c3 logs *`; `--since` and `--until` errors are Go's `time.Parse` words (`client_streams` `logs_since_and_until_fail_with_gos_time_errors`, 11 values compared with Docker on a fake engine) |
| `stats`: `--no-stream`, `--no-trunc`, `--format`, a stream whose container stops | verified | | `c3 stats *`; the stopped container stays on the table, as in Docker; `--format` uses the template engine, whose gaps are listed below |
| `stats -a` | verified | E44 | `stats all streaming`, `stats all streaming table` (lane C7, four cells) |
| `events`, `system events` | verified | E28, E40 | served by lane C4's implementation since the integration; `c3 events *` exercise it, and [System](#system) has its row |
| `cp`: both directions, `-a`, `-L`, archives on stdin and stdout, links and modes, errors | verified | E38, E42 | `c3 cp *`; progress and the summary go to stderr only on a terminal (`c3 pty cp progress summary`) |
| `cp` of a local file that grows while it is sent | partial | | sent at its first size; Docker fails the copy |
| `cp` with an engine path-stat header that is not base64 | verified | | decoded as Docker streams it (lane C7): 15 headers in `client_streams` `path_stat_headers_decode_as_docker_streams_them`, Docker's answers, unpadded, trailing data and long headers included |
| `cp` of a compressed archive from the engine | verified, intentional | | gzip through a port of Go's `compress/gzip` and `compress/flate`, with Go's words and offsets for a corrupt or cut stream and its header leniency, xz, bzip2 and zstd through `xz`, `bzip2` and `zstd` on `PATH` (lane C8), only without renaming, as in Docker (`client_streams` `compressed_archives_from_the_engine_decompress_as_go_archive_does`, with the Docker CLI's answers to three gzip bodies; 42 gzip bodies compared by hand). Intentional: Docker decodes bzip2 and zstd itself, so a corrupt one fails here with the program's own words, and without the program the copy is refused |
| Output streams: `stdcopy` frames, TTY bytes, stdin half-close, binary and large output | verified | | `c3 run stdin *`, `c3 run large stdout integrity`, `client_streams` |
| Signals: `--sig-proxy` forwarding, a third interrupt forcing the exit, interrupted requests (128 plus the signal) | verified | | `c3 run sig-proxy *`, `c3 run three interrupts force exit`, `c3 wait interrupted`, `c3 events interrupted`, `c3 stats stream interrupted` (0); offline `client_streams` `an_interrupt_ends_a_request_and_the_third_forces_an_attached_client_out` |
| Terminals: raw mode, resize and SIGWINCH, detach keys and `--detach-keys`, ^C reaching the container, restore after a forced exit | verified | E41 | `c3 pty *` |
| Bounded memory | verified | E39 | `c3 cp large out bounded`, `c3 cp large in bounded`, `c3 logs large bounded` (limit 64 MiB); see the C3 run |

## Commands (lane C4)

Cases are in `tests/client/run.py` `c4_cases` (four cells), with
offline cases in `cases.txt` (Docker CLI answers to the same fake-engine
responses, checked by `client_offline`) and the credential and context
cases of `tests/client/config.py` (no engine). Each mutating case starts
every cell from the same state, made by the Docker CLI, and compares the
command's effect through Docker CLI probes, not only its output: images
listed and inspected, containers and networks inspected, registry tag
lists, archive members (name, type, mode, owner, size, content hash),
`config.json`, and the calls a stub credential helper received. Every
option below follows Docker CLI 29.10.0; an option that is not named is
not one Docker has. Version-gated options fail before the request with
Docker's `"--X" requires API version` words, which on ctrs (API 1.47) is
the E7 gap.

### Images and archives

| Command and options | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `pull`, `image pull`: `-a`, `-q`, `--platform` (and `DOCKER_DEFAULT_PLATFORM`), deprecated `--disable-content-trust` | engine gap | verified | engine gap | `pull *` cases against a throwaway htpasswd registry; E19, E34 |
| `pull` reference, tag and platform errors | verified | verified | verified | parsed as `distribution/reference` and `containerd/platforms` do, before any request |
| `push`, `image push`: `-a`, `-q`, `--platform`, `--disable-content-trust` | engine gap | verified | engine gap | `push *`, registry tag lists probed; E20 |
| `push` notes for `manifestPushedInsteadOfIndex` and `contentMissing` | — | verified | — | the reference's single-platform push note; offline `push`, `push-quiet` |
| `tag`, `image tag` | verified | verified | verified | `tag *`: default tag, missing source, bad and digest targets |
| `rmi`, `image rm`, `image remove`: `-f`, `--no-prune`, `--platform` | verified | verified | verified, E7 | `rmi *`: several images, missing with and without `-f` (status as Docker: 1, or 0 with the error on stderr), a tag a container uses; `--platform` needs API 1.50 |
| `history`, `image history`: `--format`, `-H`, `--no-trunc`, `-q`, `--platform` | engine gap | verified | engine gap | `history *`; E21, E7 |
| `save`, `image save`: `-o`, stdout, `--platform`, several images | engine gap | verified | engine gap | `save *` compare the archives' members; refuses a terminal stdout, bad `-o` directories with Docker's words, and writes mode 0600; E22, E7 |
| `load`, `image load`: `-i`, stdin, `-q`, `--platform` | engine gap | verified | engine gap | `load *`; quiet when stdout is not a terminal, as Docker; E23, E7 |
| `import`, `image import`: file, `-`, URL, `-c`, `-m`, `--platform` | engine gap | verified | engine gap | `import *` probe the image's comment, platform, layers, env, cmd and labels; E24 |
| `export`, `container export`: `-o`, stdout | engine gap | verified | engine gap | `export *` compare the archives' members; E25 |
| `commit`, `container commit`: `-a`, `-c`, `-m`, `--no-pause`, deprecated `-p` | verified | verified | verified | `commit *` probe author, comment, env and cmd, and run the result |
| `image prune`: `-a`, `--filter`, `-f`, the confirmation prompt | engine gap | verified | engine gap | `image prune *`, labelled images only; declined and unanswered prompts exit 0 as Docker's cancelled prune; E26 |
| Large archives | — | verified | verified | a 256 MiB image through `save` (file and stdout), `load`, `export` and `import` on both engines; see the recorded run |
| `manifest inspect`, `create`, `annotate`, `push`, `rm` | verified | verified | verified | lane C10; see [Manifest lists](#manifest-lists-lane-c10) |

### Networks

| Command and options | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `network create`: `-d`, `-o`, `--label`, `--internal`, `--attachable`, `--ingress`, `--ipv4`, `--ipv6`, `--scope`, `--config-only`, `--config-from`, `--ipam-driver`, `--ipam-opt`, `--subnet`, `--ip-range`, `--gateway`, `--aux-address` | engine gap | verified | engine gap | `network create *` probe driver, flags, labels, options and IPAM; client-side IPAM checks (overlap, unmatched range or gateway) and flag errors match; E11, E12 |
| `network ls`, `list`: `-f`, `--format` (table, `json`, raw, templates, `Label`), `--no-trunc`, `-q`, `networksFormat` | verified | verified | verified | `network ls *`, offline `network-ls*`; natural name order as Docker |
| `network inspect`: `-f`, `-v`, several and missing networks | verified | verified | verified | `network inspect *` |
| `network connect`: `--alias`, `--driver-opt`, `--gw-priority`, `--ip`, `--ip6`, `--link`, `--link-local-ip` | engine gap | verified | engine gap | `network connect *` probe the endpoint; E13 |
| `network disconnect`: `-f` | verified | verified | verified | `network disconnect *` |
| `network rm`, `remove`: `-f`, several, in use, predefined | engine gap | verified | engine gap | prints Docker's `exit status 1` line after failures; E14 |
| `network prune`: `--filter`, `-f`, the prompt | verified | verified | verified | `network prune *`, labelled networks only |

### Volumes

| Command and options | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `volume create`: `-d`, `-o`, `--label`, hidden `--name`, the cluster-volume options | engine gap | verified | engine gap | `volume create *` probe driver, labels and options; E12, E15, E16 |
| `volume ls`, `list`: `-f`, `--format`, `-q`, `--cluster`, `volumesFormat` | engine gap | verified | engine gap | `volume ls *`, offline `volume-ls*`; E15 (mount point) |
| `volume inspect`: `-f`, several and missing volumes | engine gap | verified | engine gap | E15 |
| `volume rm`, `remove`: `-f`, several, in use | engine gap | verified | engine gap | E17, E18 |
| `volume prune`: `-a`, `--filter`, `-f`, the prompt, `--all` with `all=` | verified | verified | verified | `volume prune *`, labelled volumes only |
| `volume update`: `--availability` | verified | verified | verified | a local volume fails with Docker's `can only update cluster volumes` |
| Help that hides swarm-manager options | engine gap | verified | engine gap | read from the ping's `Swarm` header, as Docker does; E10 |

### System

| Command and options | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `system df`: `-v`, `--format` (table, raw, `json`, templates) | state | verified | verified | API 1.52 and later read the engine's totals; before 1.52 the client works them out, as the moby client does; the ctrs engine also hosts the reference devbox, so its counts differ |
| `system prune`: `-a`, `--volumes`, `--filter`, `-f`, the prompt with its filters | engine gap | verified | engine gap | `system prune *`; the `until` filter with `--volumes` fails before the prompt; E27 |
| `events`, `system events`: `--since`, `--until` (durations, RFC 3339, Unix times), `-f`, `--format` (`json`, templates) | engine gap | verified | engine gap | event windows both clients read; template and time errors with Go's words, status 64 for a bad format; E28. Since the C3 integration this implementation serves both lanes, with C3's interrupt handling (130) |
| `info`, `system info`, `version` | | | | lane C1, above |

### Container commands of lane C4

| Command and options | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `top`, `container top` with `ps` options | engine gap | verified | engine gap | E31 |
| `update`, `container update`: `--blkio-weight`, `--cpu-period`, `--cpu-quota`, `--cpu-rt-period`, `--cpu-rt-runtime`, `-c`, `--cpus`, `--cpuset-cpus`, `--cpuset-mems`, `-m`, `--memory-reservation`, `--memory-swap`, `--pids-limit`, `--restart`, deprecated `--kernel-memory` | verified, E29 | verified | verified, E29 | `update *` probe the host config |
| `rename`, `container rename` | verified, E32 | verified | verified, E32 | |
| `port`, `container port` | verified | verified | verified | `port *`: all, by port, by protocol, unpublished, malformed |
| `diff`, `container diff` | engine gap | verified | engine gap | rows compared as a set; E30 |
| `pause`, `unpause` | verified | verified | verified | `pause *`, `unpause *` probe the state |

### Credentials and configuration

| Item | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `login`: `-u`, `-p`, `--password-stdin`, `SERVER` forms, stored credentials, the non-terminal refusal, terminal prompts | verified, E33 | verified | verified, E33 | `login *`, `config.py` |
| `login` when the engine gives no answer (a missing or refused socket, an answer that is not HTTP): the registry checks a new login itself, over HTTPS alone with the certificate checked, as `loginClientSide` does; a login from stored credentials does not fall back | — | verified | — | `login_fallback.py` (lane C11, CTRS-145): Linux 18 / 18 request by request, basic and token auth, refused credentials, refresh tokens as identity tokens, 403 and 500; macOS the 4 cases that end before a certificate check, as Go reads `SSL_CERT_FILE` on Linux alone; `client_offline` `login_without_an_engine_answer_asks_the_registry_itself`; the lifecycle trial's `down-login`. Like `manifest`, it reads the registry's certificate directory (lane C12, CTRS-148; `certs_d.py` `login *`) |
| `logout` | verified | verified | verified | erases the server, its host and both URL forms |
| `auths` in `config.json`, identity tokens | verified | verified | verified | |
| `credsStore`, `credHelpers`, the docker-credential-* protocol | verified | verified | verified | stub helpers; get, store and erase calls compared |
| The platform's default store (`osxkeychain`, `pass`, `secretservice`) | — | verified | — | stub helpers named as the real ones; no real store is reached |
| `DOCKER_AUTH_CONFIG` | — | verified | — | read before the store; malformed values warned and ignored |
| `X-Registry-Auth` for `pull` and `push` | — | verified | — | `config.py` decodes what the engine received |
| Plugins use the selected credentials | verified | verified | verified | `buildx push *`: auths, credsStore, `DOCKER_AUTH_CONFIG`, `--config` |
| No secret in stdout or stderr | — | verified | — | `config.py` checks every case |
| Writes keep the rest of `config.json` | — | intentional | intentional | Docker drops keys it does not know |
| Web-based Docker Hub login | — | refused | refused | `--username` with `--password-stdin` works. Docker's flow is OAuth's device-code grant against `https://login.docker.com/oauth/device/code`, approved in a browser at Docker's identity provider; no local oracle can play that part, so it stays refused (lane C10) |
| `aliases` in `config.json` (only `builder`) | — | verified | — | a target is refused, as `processAliases` refuses one through cobra's `Find`, when the words its `stripFlags` leaves (no empty word, flag or flag value, nothing after `--`) are none or begin with a builtin: `""`, `" "`, `--help`, `" ps"`, `-H x ps` and `--bogus ps` are refused, `--bogus ps foo` and a plugin's name are not (lane C12, CTRS-144); `config.py` `config alias target *` (12 cases) |
| `detachKeys` in `config.json` | verified, E48 | verified | verified, E48 | used when no `--detach-keys` is given by `attach`, `start`, `exec` and `run`; `attach` and `start` refuse an invalid one as Docker does, `run` and `exec` check only the flag, as Docker's do (lane C12, CTRS-144); four-cell `c12 *` (8 cases) |
| `pruneFilters`, `psFormat`, `imagesFormat`, `networksFormat`, `volumesFormat` | verified, E43 | verified | verified, E43 | four-cell `* pruneFilters *` (container, network and volume prune, `label!` and `until`, a flag's `label!` over the file's `label`) and `* *Format` cases (lane C7) |

### Manifest lists (lane C10)

`manifest` talks to registries, never to the engine, so the engine and
integrated cells show only that neither client's answer depends on the
engine. The registry cases run against an htpasswd `registry:2` over
plain HTTP and another over TLS with a self-signed certificate, both
refilled with `tests/client/registry_seed.py`'s fixed images before
every cell; `tests/client/manifest_auth.py` runs both clients against a
fake bearer-token registry and compares every request it receives.

| Command, option or behavior | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `manifest inspect`: `--insecure`, `-v`, `--verbose`; Docker and OCI manifests, an OCI index or Docker list (printed as Docker rebuilds it from its entries), a local list or one of its entries, by tag or digest | verified | verified | verified | four-cell `manifest inspect *` (29 cases): the payload as `json.Indent` prints it (a final newline kept), the verbose `types.ImageManifest` with `Raw` in base64 and HTML-escaped nested manifests, `%v` of a manifest whose config blob is gone |
| `manifest create`: `-a`, `--amend`, `--insecure` | verified | verified | verified | `manifest create *`; the store files `<config>/manifests/<list>/<manifest>` compared byte for byte; refuses a list that exists without `--amend`, and a list as an entry |
| `manifest annotate`: `--arch`, `--os`, `--os-features`, `--os-version`, `--variant` | verified | verified | verified | `manifest annotate *`; containerd/platforms' checks and their errors |
| `manifest push`: `--insecure`, `-p`, `--purge`; same repository, another repository (blob mounts, then each manifest by digest), Windows entries | verified | verified | verified | `manifest push *` probe the pushed list in the registry; the plain-HTTP, no-platform, cross-registry and missing-list errors |
| `manifest rm` | verified | verified | verified | `manifest rm *`: several lists, a missing one, a bad reference, errors joined as `errors.Join` joins them |
| Usage, help, argument counts, flag errors | verified | verified | verified | `help manifest *`, `manifest alone` (the usage after a blank line, on stderr), unknown command |
| Endpoints: HTTPS with the platform's trust store; with `--insecure` the certificate unchecked and plain HTTP after it | verified | verified | verified | `* plain http`, `* tls *`; without `--insecure` a plain HTTP registry is `no such manifest` (inspect) or Docker's `server gave HTTP response to HTTPS client` (push), and a self-signed one `x509: certificate signed by unknown authority` |
| Basic authentication (htpasswd), stored credentials, no or wrong credentials | verified | verified | verified | `* no credentials`, `* wrong password`; credentials come from `config.json`, the helpers and `DOCKER_AUTH_CONFIG` as for `pull` |
| Bearer tokens: anonymous, account and password, identity token (OAuth refresh), registry token, a realm with its own query, a mount's extra scope, token service errors | — | verified | — | `manifest_auth.py` 20 cases, request by request; one anonymous `inspect` of an ECR Public index matched once by hand |
| distribution's error bodies: errcode lists (a bare code ends the search, a code with detail moves on), HTML, a 500, several errors | — | verified | — | `manifest_auth.py` `inspect * error*` |
| Connection errors | — | verified | — | `manifest inspect refused` (`dial tcp ADDRESS: connect: connection refused`, the first address resolved) |
| Other TLS failures (a name mismatch, an expired or not yet valid certificate, a server's alert) | — | partial | — | Go's `x509` and `tls` words wherever the certificate is checked by webpki, which on Linux is always and on macOS is with a certificate directory or `SSL_CERT_FILE`: `x509: certificate is valid for …, not HOST`, `cannot validate certificate for IP because it doesn't contain any IP SANs`, `is not valid for any names`, `certificate has expired or is not yet valid: current time … is after …`, and `remote error: tls: …` for any alert (lane C12, CTRS-150; `certs_d.py` `certificate *`, `client certificate not offered`). With macOS's platform verifier a name mismatch, a chain to no trusted root that Security.framework does not report as `errSecNotTrusted`, and other Security.framework codes stay in rustls's words: Go prints the certificate's names or Security.framework's description of it, which rustls-platform-verifier does not pass on (a follow-up: wrapping h12tiny-tls-system's verifier). A certificate with no SANs whose CN is the host reads Go's `certificate relies on legacy Common Name field, use SANs instead` since lane C13 (CTRS-173; a second handshake reads the certificate, which the verifier does not pass on), except through a proxy |
| `HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` (and their lowercase names) | — | verified | — | `proxy.py` 32 cases against the pinned CLI, every proxy and registry request compared (lane C12, CTRS-149): Go's `ProxyFromEnvironment` choice (never loopback or `localhost`, `NO_PROXY` names, suffixes, `*.` wildcards, ports, IPs, CIDRs and `*`; an empty value as unset; a value without a scheme as `http://`; an unparsable one as none; `HTTP_PROXY` refused under `REQUEST_METHOD`), an https URL through `CONNECT` and an http one in absolute form, `http`, `https` and `socks5`/`socks5h` proxies with their URL's credentials, and Go's words for a proxy that refuses, asks for credentials, closes or answers in something else. The ctrs-image unit tests cover the `NO_PROXY` matches no loopback case can reach |
| `/etc/docker/certs.d/HOST:PORT` (a registry's `.crt` CAs, `.cert` and `.key` client certificates), and under rootlesskit on Linux `$XDG_CONFIG_HOME/docker/certs.d` | — | verified on Linux | — | `certs_d.py` 25 cases (lane C12, CTRS-148), the Linux Docker CLI 29.10.0 and `ctrs client` as root in an `alpine:3.22` container writing the real directory: a CA there and not for another port, files that are not PEM or not `.crt`, client certificates for `inspect`, `push` (also under `--insecure`, which keeps them) and the client-side `login`, `--insecure` `inspect` reading none, Go's `missing key …` and `tls.X509KeyPair` refusals, and a server's `remote error: tls: certificate required`. On macOS both clients read only the root-owned `/etc/docker/certs.d`, which no case can write, so there `certs.rs`'s reading is unit-tested on a scratch directory. A key that is not PKCS #1, #8 or SEC 1 reads `tls: failed to parse private key` without the ASN.1 detail Go appends |

### Contexts

| Command and options | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `context ls`, `list`: `--format`, `-q` | — | verified | — | `config.py`; the default context's endpoint is `-H`, else `DOCKER_HOST`, else the ctrs socket (intentional) |
| `context inspect`: `-f`, several and missing contexts | — | verified | — | templates see Docker's typed shape (`.Metadata.Metadata`) |
| `context show` | — | verified | — | names Docker's current context, `currentContext` included (lane C7), the context endpoint selection uses (lane C10) |
| `context use` | — | verified | — | writes `currentContext` as Docker does, changing only that key; later commands follow it (lane C10) |
| `context create`: `--description`, `--docker` (`host`, `ca`, `cert`, `key`, `skip-tls-verify`, `from`), `--from`, from the current context | — | verified | — | `config.py` `context create *`: the store's files and modes compared byte for byte; since lane C13 any endpoint is written, checked first as Docker's `ClientOpts` checks it (an `ssh://` URL, a TCP host's CA, certificate and key: `invalid docker endpoint options: …`) |
| `context export`: file, `-`, the default context, TLS files | — | verified, intentional | — | archives byte for byte as Docker's; no empty file is left when the context is missing (intentional) |
| `context import`: tar, zip, `-`, TLS files, Docker's errors | — | verified, intentional | — | a failed import writes nothing, where Docker leaves the metadata it read (intentional); any endpoint is written since lane C13 |
| `context rm`, `remove`: `-f`, the current context | — | verified, intentional | — | `currentContext` is cleared only when it names the removed context (intentional) |
| `context update`: `--description`, `--docker` | — | verified | — | TLS files replaced as Docker does; any endpoint is written, checked first as `context create` checks it (lane C13) |

## Go template expression gaps

`--format` executes Go's `text/template` grammar with Docker's functions
(`templates/templates.go`). These differences remain:

| Expression | Docker CLI | `ctrs client` |
| --- | --- | --- |
| A whole struct of `inspect`, `container`, `image`, `network` and `volume inspect` and `info` | Go's struct form, `{running true …}` | the same since lane C8 (`gotype.rs` over the moby types `tests/client/gotypes` reads); a pointer inside a struct prints `0xc000010000` where Go prints its address. Whole formatter contexts (`ps`, `images`, … `--format '{{.}}'`) still print their fields, not Go's private ones |
| `{{json X}}` of engine data | re-encoded through Docker's types: struct order, zero values for missing fields, unknown fields dropped | the same since lane C8 for the types above |
| A field Docker's type has but the engine left out | the type's zero value | the same since lane C8 for the types above |
| A method of Docker's types, such as `.Created.Unix`, `.HostIP.Is4` or `.HostConfig.NetworkMode.IsHost` | called | called since lane C9 (`gomethod.rs`), over the method sets `tests/client/gotypes` reads by reflection, with Go's argument conversion, counts, result rules and errors, and pointer methods only on an addressable value. Refused with `ctrs client does not support calling TYPE.METHOD in a template`: the methods that hash (`digest.Algorithm`'s `FromString`, `Digester`, …), encode in a binary form (`Time.MarshalBinary`, `GobEncode`), change their receiver (`UnmarshalText`, `GobDecode`, `Set`), return an iterator (`PortRange.All`) or a verifier (`Digest.Verifier`) |
| `index` of a missing key | the map element's zero value | the same since lane C9 for Docker's typed maps and decoded JSON; `""` in the maps of strings `ctrs client` builds itself, `<nil>` in its other maps |
| `define`, `template`, `block`, `call` | supported | refused when parsed |
| `printf` verbs | all of `fmt` | all of `fmt` on Docker's typed values since lane C13 (CTRS-173, `gofmt.rs`, a port of `printValue` over the types `tests/client/gotypes` reads): field names under `%+v`; Go syntax under `%#v`, `time.Time`'s `GoString` and the unexported fields of `netip` and port values included; `%p`; `%E`, `%G`; `*` widths and precisions with Go's `BADWIDTH` and `BADPREC`; the `#` prefixes; a verb applied field by field to a struct without `String`; pointers followed only at the top; no `String` method called while a bad verb's argument prints (`client_offline` `c13-printf-*`). An address reads `0xc000010000` where Go prints the value's own, and `%d` or `%x` of one is that address's number. A width pads each value of a struct, slice or map rather than the composite, and a bad verb's value inside its `%!verb(type=)`; a `*time.Location` prints its own fields under a verb that calls no `String` method, as Go 1.27 lays `time.Location` out, for UTC and for the fixed zone a parsed offset makes, the pointer it caches printing as this client's address; the local zone's tables are the host's tzdata, which this client reads only for its name (lane C13, CTRS-189; `client_offline` `c13-printf-width*`, `c13-printf-location-utc`, `template` tests) |
| Integer kinds | `int`, `int64`, `uint` differ | one integer kind |
| Error text | Go's messages | Go's for unknown fields, missing keys, nil pointers, argument counts and types, and method results, at the node Go's execution last stood on (`{{json.State}}` at `<json>`); since lane C9 types are named as `reflect` names them (`int64`, `[]string`, `container.Isolation`, `interface {}` for a member of `inspect`'s raw pass); since lane C12 also the lists `version` and `info` build (`[]system.ComponentVersion`, `[]string`, `[]manager.Plugin`, CTRS-143); other messages may be worded differently |
| A member of decoded JSON that is `null`, as an action | `<no value>` | the same since lane C9 (C8 printed `<nil>`) |
| `len`, `printf` verbs, `%T` and `eq` on Docker's typed values | Go's (`len` of a `HardwareAddr` is its bytes, `%d` of a `time.Month` its number, `%x` of a Stringer its text in hex) | the same since lane C12 (CTRS-142): `len` of a `HardwareAddr` or `[]byte` counts its bytes and of a typed number fails `len of type int`, `%T` names the dynamic type (`int`, `int64`, `*container.State`, `time.Month`, `network.HardwareAddr`, `json.Number` in `inspect`'s raw pass), `eq`, `ne` and the orderings take `time.Month`, `Weekday`, `Duration` and `FileMode` as integers and compare addresses, prefixes and ports by value; `client_offline` `c12-*` cases |

## Intentional differences

| Item | Docker CLI | `ctrs client` |
| --- | --- | --- |
| Default context's endpoint | `DOCKER_HOST`, else `/var/run/docker.sock` | `DOCKER_HOST`, else the ctrs socket |
| Client identity in `version`, `info`, `--version` | `Docker Engine - Community`, 29.10.0 | `ctrs` and its version |
| Program name in usage and help | `docker` | `ctrs client` |
| Top-level help | every command | native commands, then those not implemented |
| `User-Agent` | `Docker-Client/29.10.0 (darwin)` | `ctrs-client/VERSION (macos)` |
| A `config.json` write (`login`, `logout`, `context use`, `context rm -f`) | rewrites the file from its Go type: unknown keys and fields dropped, `"auths": {}` added | changes only the entry, keeping every other key, value and the key order |
| A malformed `config.json` | warned about, then overwritten by the next write | warned about, never overwritten |
| Docker Hub logout with a web-login token | revokes the refresh token with Docker's identity provider | erases the tokens and says they were not revoked |
| An archive that breaks off, or a SIGINT, SIGTERM, SIGHUP or SIGQUIT while `save -o` or `export -o` has its temporary file | the partial file is renamed into place | no file is left, and the client dies by the signal; `client_offline` `a_signal_while_saving_to_a_file_leaves_no_file_and_ends_the_client` |
| A failed `context import` or `context export` | leaves the metadata read so far, or an empty archive file | leaves nothing |
| `context rm -f` of the context `DOCKER_CONTEXT` or `--context` selects | clears `currentContext` whatever it names, and rewrites `config.json` | clears `currentContext` only when it names that context |
| A `manifest` store write | `os.WriteFile` over the file, so a crash can leave part of one | the whole file written in the store's root, synced, then renamed into place |
| `manifest` and client-side `login` TLS failures that macOS's platform verifier finds: a name mismatch, a chain Security.framework rejects other than as `errSecNotTrusted` | Go's `x509` words, with the certificate's names or Security.framework's description | rustls's words (a follow-up: wrapping h12tiny-tls-system's verifier) |
| A TLS handshake answered by bytes that are not TLS and do not begin `HTTP/`, on a direct registry connection | `tls: first record does not look like a TLS handshake`, and no plain HTTP after it under `--insecure` | `http: server gave HTTP response to HTTPS client`, the words for an `HTTP/` answer, and plain HTTP after it under `--insecure` (lane C11): rustls reports any first byte that is no TLS record type alike, and h12tiny-client-sync's direct connection does not expose the bytes; through a proxy, and to a TCP engine, whose connections this client reads itself, it reads as Docker's (lanes C12, C13; a follow-up) |
| TLS on and no host given (`--tls`, `DOCKER_TLS_VERIFY` and neither `-H` nor `DOCKER_HOST`) | Docker's TLS default, `tcp://localhost:2376` | the ctrs socket, the default endpoint's ctrs difference; its TLS files are read and unused, as for any socket. An empty `-H` is Docker's TLS default in both |
| An `ssh://` host's command | `ssh`'s standard input and output are two pipes | one end of a socket pair, which ssh reads and writes alike (lane C13) |
| SIGHUP during `run -it` | dies by SIGHUP with the terminal still raw | restores the terminal, then dies by SIGHUP; `c3 pty raw mode restored after hangup` |
| An interrupted `logs -f` | exits 130, or 1 with `use of closed network connection`, as its cancellation races | exits 130; `c3 logs follow interrupted` |
| buildx or Compose missing | `build` and `bake` point at docs.docker.com; `compose` and `buildx` are unknown commands | Docker's words, then one line naming the plugin steps of ctrs's `docs/install.md` (lane C8, CTRS-123); `plugins.py` `missing_plugins_name_the_install_steps` |
| A corrupt bzip2 or zstd archive from `cp` | Go's decoders' words | the words of `bzip2` or `zstd` on `PATH` |
| A stream that ends inside a `stdcopy` frame over 1 MiB | drops the partial frame | writes the part that arrived |

## Engine gaps found

Both clients agree on each of these, and the ctrs engine differs from Docker
Engine 29.5.2. They belong to the engine lanes.

| ID | Difference on ctrs |
| --- | --- |
| E1 | Containers created within the same second list oldest first; Docker lists newest first. |
| E2 | `images`: `Size` is the compressed size (4.13MB for `alpine:3.22`, 13.4MB on Docker), `Manifests` are absent (content size 0B), and `Containers` is -1 (no in-use mark, `N/A`). |
| E3 | `docker tag` makes a separate image record: `RepoTags` and `RepoDigests` of the image miss the new name. |
| E4 | `SizeRw` and `SizeRootFs` are absent for `ps -s` and `inspect -s`. |
| E5 | `/info` has no `Plugins`. |
| E6 | A missing image reports `No such image: c1-missing`, without Docker's `:latest`. |
| E7 | API 1.47: features of later API versions are hidden or refused, such as `image inspect --platform` (1.49). |
| E8 | Inspect JSON keys are in alphabetical order, with a field set that differs from Docker's types. |
| E9 | The image ID is the config digest; Docker's containerd store reports the index digest. |
| E10 | The ping has no `Swarm` header, so help shows the swarm-manager options (`volume create` cluster options, `volume ls --cluster`, `volume update --availability`) that Docker hides on a non-manager. |
| E11 | `network create -o com.docker.network.bridge.enable_icc=false` is refused (`ctrs does not support network option …`). |
| E12 | An unknown network or volume driver fails with ctrs's words (`Ctrs supports only bridge networks, not X`); Docker's are `plugin "X" not found`. |
| E13 | `network connect`: the endpoint's `DriverOpts` read back `null` and `--driver-opt` values are not kept; `Aliases` is `null` where Docker has `[]`. |
| E14 | `network rm` of a network in use does not list its endpoints (`(name:"…" id:"…")`). |
| E15 | Volumes: `Labels` and `Options` are `{}` where Docker has `null`; the mount point is under `/var/lib/ctrs/volumes`. |
| E16 | `volume create` with cluster-volume options succeeds on an engine that is not a swarm manager and ignores them; Docker refuses with `This node is not a swarm manager`. |
| E17 | `volume rm -f` of a missing volume fails; Docker succeeds. |
| E18 | Removing a volume in use names the container; Docker gives its ID. |
| E19 | `pull`: registry failures (a missing tag, no credentials) arrive in the progress stream after `Pulling from`, in ctrs's words; Docker fails the request (`failed to resolve reference …`). A present layer prints `Already exists`, and D8's `Downloaded newer image` remains. |
| E20 | `push`: no `manifestPushedInsteadOfIndex` auxiliary message (ctrs prints that note as a status line, so the client's note is missing); `push -a` of a repository without `latest` fails (`An image does not exist locally with the tag`); a missing tag and missing credentials fail in other words, the missing tag as a request error. |
| E21 | `history` sizes are compressed sizes (4.13MB where Docker has 9.2MB), as E2. |
| E22 | `save`: the OCI layout differs: no `blobs` and `blobs/sha256` directory members, blobs mode 0644 (Docker 0444), an `oci-layout` member and another `index.json`. |
| E23 | `load` of a file that is not an archive, or of empty input, fails in ctrs's words (`failed to read entire block`, `not an image archive: …`); Docker's are `unexpected EOF` and `unrecognized image format`. |
| E24 | `import`: `Config.Env` is `[]` where Docker has `null`; importing a file that is not a tar fails with `unexpected EOF`. |
| E25 | `export`: tar modes carry the file-type bits (`040755`), and the entries Docker's container rootfs has (`.dockerenv`, `dev/console`, `dev/pts`, `dev/shm`, `etc/resolv.conf`) are missing. |
| E26 | `image prune` reports the removed records' sizes (10.24kB for an imported image Docker counts as 970B), as D8 recorded. |
| E27 | The build-cache prune refuses a `label` filter (`invalid filter 'label'`), so `system prune --filter label=…` fails after the other prunes ran. |
| E28 | `events` has no network events (`create`, `destroy`). |
| E29 | `update` errors lack Docker's `Cannot update container ID:` prefix. |
| E30 | `diff` lists `A /etc/resolv.conf`, which Docker does not. |
| E31 | `top` ignores `ps` options, and its columns are not those of the reference's `ps`; a stopped container's error says `Container`, Docker's `container`. |
| E32 | `rename` to a taken name fails in other words. |
| E33 | A refused login is answered with 401 and the registry's words; Docker's engine answers with another status (`login attempt to … failed with status: 401 Unauthorized`), so for stored credentials Docker prints `Login did not succeed, error: …` and both clients print `Stored credentials invalid or expired` on ctrs. |
| E34 | `images REPOSITORY` with a registry port lists nothing (D8's finding), so `pull -a` cannot be checked through it. |
| E35 | `stop -s SIGNAL` does not send the signal: a container that traps SIGUSR1 is killed (137), where Docker's exits 42 from its handler. |
| E36 | A permission failure of the process to run is worded `Permission denied (os error 13)`, so the Docker CLI exits 125 where Docker's wording gives 126. |
| E37 | Container inspect has `null` `PortBindings`, `ExposedPorts`, `Volumes` and `Tmpfs` where Docker has `{}` or the values set. |
| E38 | `cp` from a container drops hard links, and extracted directories keep the time of extraction; Docker keeps both. |
| E39 | `logs` of a container that wrote 268 MB returned 21 MB; Docker returned all of it. |
| E40 | `events` has no `attach` events and does not order `start` before `die` as Docker does. |
| E41 | About one run in ten of a TTY container, `stty` reports that standard input is not a tty, with both clients. |
| E42 | Name-conflict, `kill`, `rm` and `cp` errors name the container's ID or differ in wording from Docker. |
| E43 | `container prune` reports `Total reclaimed space: 0B` for a removed container; Docker counts its writable layer (4.096kB for a never-started `alpine` container). |
| E44 | `stats -a` shows `--` for a stopped container's name; Docker shows the name. |
| E45 | `/info`'s `Swarm.LocalNodeState` is empty where Docker's is `inactive`, so `info` prints `Swarm:` with nothing after it; its `Plugins` list ctrs's own network and log drivers (lane C8's `info structs`). |
| E46 | At engine start, an `on-failure:3` container that exited 7 on the engine's own SIGTERM stays exited; Docker restarts it, as `ShouldRestart` allows a non-zero exit (lane C11's lifecycle trial; the Docker CLI on the macOS ctrs engine saw the same). |
| E47 | At engine stop, an `events` stream gets only `die` for a container the stop ends, then breaks off, so both clients print `unexpected EOF` and exit 1; Docker sends `kill`, `stop`, `die` and ends the stream, exit 0 (lane C11). |
| E48 | An exec created with `DetachKeys` the engine cannot read (`bogus`) runs; Docker Engine refuses it with 400 `Invalid escape keys (bogus) provided`, which both clients print (lane C12's `c12 exec invalid config detach keys`). |

## Plugin host (lane C2)

| Item | Status | Evidence and notes |
| --- | --- | --- |
| Plugin search order and shadowing; an invalid plugin hides later ones; broken links skipped | verified | `tests/client/plugins.py` |
| Metadata validation and built-in name conflicts | verified | `tests/client/plugins.py` |
| Argument, global-option, environment, stream and working-directory forwarding | verified | `tests/client/plugins.py` |
| Exit codes, including 255 when a plugin is killed by a signal | verified | `tests/client/plugins.py` |
| Cancellation by pipe, by a third signal, when the client is killed, and by terminal ^C | verified | `tests/client/plugins.py` |
| `build`, `image build`, `builder` and `bake` forwarding, and `BUILDX_BUILDER` | verified | `tests/client/plugins.py` |
| `system dial-stdio` | verified | `tests/client/plugins.py` on Unix endpoints; `transports.py` `dial-stdio *` over TCP, TLS (half-closed by close_notify, as Go's `tls.Conn`) and ssh. It pings the engine first, as Docker's `Client()` does |
| First builds, `buildx build`, `compose build`, `compose up --build --wait` | verified in all four cells | `tests/client/plugins_build.py` |
| Managed builder without a Docker executable | verified, ctrs only | `tests/client/plugins_build.py` |
| Long macOS `TMPDIR` | intentional | ctrs falls back to the per-user temp directory; the Docker CLI hangs (CTRS-41) |
| Legacy builder (`DOCKER_BUILDKIT=0`, or no buildx) | refused | without buildx, after Docker's warning and the line naming ctrs's plugin install steps (intentional, lane C8) |
| `aliases` and `DOCKER_BUILDKIT` checks before every command | unqualified | run before every top-level command since `134f698`; `plugins.py` covers build commands and plugins |
| `ctrs-client` reentry; the default endpoint passed to plugins as `DOCKER_HOST` | ctrs only | `tests/client/plugins.py` |
| `help PLUGIN`, `--help PLUGIN` | verified | `client_offline`; matched by hand against Docker CLI 29.10.0 |
| Plugin hooks (`features.hooks`, `DOCKER_CLI_HOOKS`, `DOCKER_CLI_HINTS`; `plugins.NAME.hooks` and `error-hooks`) | verified | `plugins.py` `hooks` (lane C12, CTRS-65): with hooks on and stdout a terminal, the command's error printed first, then each matching plugin run with `docker-cli-plugin-hooks` and Go's request JSON (`RootCmd`, the flags given, `CommandError`), its template's `command`, `flagValue`, `argValue`, `flag` and `arg`, the generic messages and `What's next:` grouped as Docker prints them, and its refusals (an unknown type, more than ten lines, a failing hook) logged at debug level; a plugin command's hooks with its naive flags; nothing off a terminal. `flagValue` of a flag left unset reads pflag's `Value.String` as Docker's does: the `(default X)` Docker's help prints for the flag, else its type's zero string (`""` for Docker's list and filter options, `<nil>` for an IP), and the values `context ls` and `ps` give `--format` as they run (lane C13, CTRS-173; `plugins.py` `hook_flag_defaults`, 80 command paths). A flag given more than once reads the aggregate its type holds (`[a=b c=d]` for Docker's list options, `[linux/amd64,linux/arm64]` for a string slice, `{"label":{"a":true}}` for filters, `map[a:b c:d]` for map options), and `run` and `create`'s flags read as Docker's option types render them (`1MiB` for a size, `1.500` for `--cpus`, `1m30s` for a duration, `bind /tmp /x` for a mount, `[nofile=1024:2048]` for ulimits, `{ -1 [] [[gpu]] map[]}` for `--gpus all`) since lane C13 (CTRS-189; `hook_function`'s tests, checked against the pinned CLI's hook answers). A flag the command's parse refused before reaching the flags after it reads its default here, where Docker's pflag keeps the values it had parsed; and `run --env` reads in the order given, where Docker prints the order of a Go map, which varies between runs. A run whose client cannot be made (`Failed to initialize: …`) runs no hook, as Docker's `Client()` exits there (`plugins.py` `hooks`); the hooks run in `config.json`'s order, where Docker's map order varies |
| Plugins listed in `info` and `--help` | verified | `plugins.py` `info_lists_plugins`, `help_lists_plugins` (lane C12, CTRS-64): `ListPlugins`' first candidate of each name with its shadowed paths, in natural name order, broken links only under `-D`; `info`'s client section and its `WARNING: Plugin … is not valid` lines, `.ClientInfo.Plugins` as `[]manager.Plugin` (its fields, `Err` and `MarshalJSON`); the top-level help lists each valid, visible plugin as `NAME*` among its commands and the invalid ones under Docker's `Invalid Plugins:`, padded to the longest root name as cobra pads it. The rest of the top-level help is this client's own (intentional) |
| Plugins over endpoints that are not Unix sockets | verified | the plugin gets the client's arguments and environment unchanged and reaches the engine itself, as under Docker (lane C13, CTRS-67); `transports.py` `plugin over tcp`, `over tls`, `over ssh`, `over a tls context` |
