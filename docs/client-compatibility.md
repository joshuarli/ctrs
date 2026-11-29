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
| **intentional** | A declared difference of `ctrs client`. |
| **refused** | The client fails explicitly. It never falls back to Docker. |
| **not implemented** | The command fails with `… is not implemented yet; it does not fall back to Docker` (exit 1). |
| **unqualified** | Implemented, with no cell evidence. |
| **ctrs only** | ctrs's own contract; Docker has no equivalent. |

The four-cell runner compares exit status, stdout and stderr. Its declared
normalizations are the client's name in usage and help text, relative times
("3 minutes ago", "Up 2 hours") and the column padding they change, and,
across engines only, object IDs and absolute timestamps. Rows of one image's
repositories, which Docker orders by Go map iteration, compare as a multiset.
`tests/client/run.py` documents each rule.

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

## Global options, endpoint and configuration

The precedence is recorded in [decisions.md](decisions.md) (2026-11-28,
`ctrs client` endpoint, config and API-version precedence).

| Item | Engine | Client | Integrated | Evidence and notes |
| --- | --- | --- | --- | --- |
| `-H`, `--host` with `unix://` | verified | verified | verified | every case; a second `-H` fails with 125 (unit test) |
| `-H` with `tcp://`, `ssh://`, `fd://`, `npipe://`, or no scheme | — | refused | refused | `client_offline` `missing_and_refused_sockets_fail_with_dockers_words`; unsupported transports are explicit gaps |
| `-H` with an unknown scheme | verified | verified | verified | case `bad host` |
| `-c`, `--context` naming a local Unix context | engine gap | verified | engine gap | case `context flag`; the gap is ctrs's container order |
| `DOCKER_CONTEXT` | engine gap | verified | engine gap | case `context env` |
| `DOCKER_HOST` | — | verified | — | offline; it wins over `DOCKER_CONTEXT`, as in Docker |
| `--context` together with `-H` | verified | verified | verified | case `host and context` |
| A context that does not exist | verified | verified | verified | case `context missing` |
| No selector: the ctrs socket | — | intentional | intentional | offline; Docker uses `/var/run/docker.sock` |
| `currentContext` in `config.json` | — | intentional | intentional | ignored, so `docker context use` cannot redirect `ctrs client`; offline `contexts_resolve_from_the_selected_config_directory` |
| `--config`, `DOCKER_CONFIG` | — | verified | verified | offline, and every cell uses `DOCKER_CONFIG` |
| API negotiation (`HEAD /_ping`, then the lower version) | identity | verified | verified | case `version negotiated api`; offline negotiation tests |
| `DOCKER_API_VERSION` at or below the server | verified | verified | verified | case `version DOCKER_API_VERSION` (1.44) |
| `DOCKER_API_VERSION` above the server | identity | verified | verified | lowered to the server's, as Docker 29.10 does |
| A malformed `DOCKER_API_VERSION` | verified | verified | verified | case `bad api version` |
| A server below API 1.40 | — | verified | — | offline; not negotiated, requests go to `/v1.57`, as in Docker |
| `HttpHeaders` in `config.json`, `DOCKER_CUSTOM_HEADERS` | — | partial | — | offline, request headers matched against Docker on a fake engine; quoted CSV fields in the variable are refused |
| `psFormat`, `imagesFormat` in `config.json` | — | unqualified | — | offline test of the precedence only |
| A malformed `config.json` | — | partial | — | warned and ignored, as in Docker; the JSON error text is serde's, not Go's |
| `-D`, `--debug` | — | partial | — | shown in `info` and passed to plugins; no debug log |
| `-l`, `--log-level` | — | partial | — | validated with Docker's error; no log output |
| `--tls`, `--tlsverify`, `--tlscacert`, `--tlscert`, `--tlskey`, `DOCKER_TLS`, `DOCKER_TLS_VERIFY` | — | unqualified | — | accepted and ignored for Unix sockets, as Docker ignores them |
| `-v`, `--version` | — | intentional | intentional | prints `ctrs client version VERSION` |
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
| `info -f`, `--format` | identity, engine gap | verified | verified, engine gap | `{{json .Plugins}}`: ctrs reports no plugins (E5) |
| `system info` | — | verified | — | alias; help case |
| `ps` | verified | verified | verified | |
| `ps -a`, `--no-trunc`, `-n`, `--format table`, `--format json`, `--format raw` | engine gap | verified | engine gap | E1, container order |
| `ps -q`, `-l`, `--filter` (`label`, `status`, `name`) | verified | verified | verified | |
| `ps -s`, `--size` | engine gap | verified | engine gap | E4, sizes |
| `ps` argument, flag, int and filter errors | verified | verified | verified | exits 1 and 125 as Docker |
| `ps --format` unknown field | verified | verified | verified | checked before the request, as Docker does |
| `container ls`, `list`, `ps` | engine gap | verified | engine gap | E1 |
| `images` (tree view) | engine gap | verified | engine gap | E2, E3, E9 |
| `images` on a terminal | — | partial | — | the plain tree view only; Docker adds a legend, colors and a width limit |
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
| `image inspect --platform` | — | refused | refused | not implemented yet |
| Unknown command | verified | verified | verified | plugin lookup first (C2) |
| Every other Docker command (`run`, `exec`, `logs`, `pull`, `network`, …) | — | not implemented | not implemented | lanes C3 and C4 |

## Go template expression gaps

`--format` executes Go's `text/template` grammar with Docker's functions
(`templates/templates.go`). These differences remain:

| Expression | Docker CLI | `ctrs client` |
| --- | --- | --- |
| A whole struct, such as `{{.State}}`, `{{.Mounts}}`, `{{.NetworkSettings.Ports}}` | Go's struct form, `{running true …}` | Go's map form, `map[Dead:false …]` |
| `{{json X}}` of engine data | re-encoded through Docker's types: struct order, zero values for missing fields, unknown fields dropped | the engine's JSON in its own order. Same output on the reference engine; differs on ctrs (E8) |
| A field Docker's type has but the engine left out | the type's zero value | the zero value only for the `omitempty` fields of container, image, network and volume inspect, and for `system.Info`; otherwise `map has no entry for key` |
| `index` of a missing key | the map element's zero value | `""` in maps of strings, `<nil>` in other maps |
| `define`, `template`, `block`, `call` | supported | refused when parsed |
| `printf` verbs | all of `fmt` | `%v %s %d %q %x %X %t %f %e %g %c %%` with flags, width and precision; others print `%!verb(…)` |
| Integer kinds | `int`, `int64`, `uint` differ | one integer kind |
| Error text | Go's messages | Go's for unknown fields, missing keys, nil pointers and argument counts; other messages may be worded differently |

## Intentional differences

| Item | Docker CLI | `ctrs client` |
| --- | --- | --- |
| Default endpoint | `currentContext`, else `/var/run/docker.sock` | the ctrs socket |
| Client identity in `version`, `info`, `--version` | `Docker Engine - Community`, 29.10.0 | `ctrs` and its version |
| Program name in usage and help | `docker` | `ctrs client` |
| Top-level help | every command | native commands, then those not implemented |
| `User-Agent` | `Docker-Client/29.10.0 (darwin)` | `ctrs-client/VERSION (macos)` |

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

## Plugin host (lane C2)

| Item | Status | Evidence and notes |
| --- | --- | --- |
| Plugin search order and shadowing; an invalid plugin hides later ones; broken links skipped | verified | `tests/client/plugins.py` |
| Metadata validation and built-in name conflicts | verified | `tests/client/plugins.py` |
| Argument, global-option, environment, stream and working-directory forwarding | verified | `tests/client/plugins.py` |
| Exit codes, including 255 when a plugin is killed by a signal | verified | `tests/client/plugins.py` |
| Cancellation by pipe, by a third signal, when the client is killed, and by terminal ^C | verified | `tests/client/plugins.py` |
| `build`, `image build`, `builder` and `bake` forwarding, and `BUILDX_BUILDER` | verified | `tests/client/plugins.py` |
| `system dial-stdio` on Unix endpoints | verified | `tests/client/plugins.py` |
| First builds, `buildx build`, `compose build`, `compose up --build --wait` | verified in all four cells | `tests/client/plugins_build.py` |
| Managed builder without a Docker executable | verified, ctrs only | `tests/client/plugins_build.py` |
| Long macOS `TMPDIR` | intentional | ctrs falls back to the per-user temp directory; the Docker CLI hangs (CTRS-41) |
| Legacy builder (`DOCKER_BUILDKIT=0`, or no buildx) | refused | |
| `aliases` and `DOCKER_BUILDKIT` checks before every command | unqualified | run before every top-level command since `134f698`; `plugins.py` covers build commands and plugins |
| `ctrs-client` reentry; the default endpoint passed to plugins as `DOCKER_HOST` | ctrs only | `tests/client/plugins.py` |
| `help PLUGIN`, `--help PLUGIN` | verified | `client_offline`; matched by hand against Docker CLI 29.10.0 |
| Plugin hooks | not implemented | CTRS-65 |
| Plugins listed in `info` and `--help` | not implemented | CTRS-64 |
| Plugins over endpoints that are not Unix sockets | not implemented | CTRS-67 |
