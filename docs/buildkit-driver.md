# Docker-driver `docker buildx build` — design note

Status: historical design note. Current performance work is in
`docs/roadmap.md`. Historical pilots identified a
W6/W7 default-driver gap, but the 2026-11-15 scoring/input audit withdrew
their qualification and precise magnitudes. Rebaseline real application
builds before choosing/promoting a change; this design note does not
close the gap or establish that it is the only remaining loss.
Protocol observations below were verified against buildx
v0.22.0 source and live `docker buildx ls`/`build` probes on 2026-11-15.

## What buildx actually requires

The implicit `default` builder resolves its driver per docker endpoint
via `driver.GetDefaultFactory` (lowest `Priority` wins):

- `docker` driver `Priority` = 10 **iff**
  `Client.DialHijack("/grpc", "h2c")` succeeds, else 99
  (`driver/docker/factory.go`). docker-container is the fallback.
- `Builder-Version` on `/_ping` is **not** consulted (falsified: ctrs
  header 1→2 changed nothing).
- The docker driver then speaks BuildKit directly
  (`driver/docker/driver.go`):
  - `Dial` → hijacked `/grpc`, h2c (HTTP/2 prior knowledge) carrying the
    BuildKit control API (Solve, workers, session, history, prune).
  - session dialer → hijacked `/session` with proto + metadata,
    carrying the BuildKit session protocol (build context, secrets,
    ssh, auth, llb bridge).
  - `Version()` → `ServerVersion` + buildkit version resolution.
  - `Features()` → `client.ListWorkers`, checks the
    `org.mobyproject.buildkit.worker.snapshotter` worker label;
    `DefaultLoad` is always true.
- It **never uses `POST /build`** — ctrs's classic-API builder cannot
  serve it at all.

## Why a plain proxy is not enough

Proxying `/grpc`+`/session` bytes to a standalone buildkitd gives
protocol compatibility but **not** the store-direct benefit: with an
oci/containerd worker, `type=docker` export still streams the full
image tar back through Solve to buildx, which then `POST /images/load`s
it — the same crossing as docker-container, plus a relay hop. The
in-store write on real Docker comes from moby's embedded worker
(builder-next), which standalone buildkitd does not have.

## Recommended path: `/grpc` proxy + exporter rewrite to mirror push

ctrs already has every ingest-side piece: the build mirror accepts
OCI pushes from buildkitd (`/v2/<token>/push/…`), content-addressed
blob ingest with dedup, manifest→image-record mapping, and retag on
success (see `crates/ctrs/src/daemon/mirror.rs`,
`builder.rs` push export). The missing piece is only the front door.

1. **Dedicated buildkitd target.** A ctrs-managed buildkitd (the
   managed-builder image/config already exists: privileged container,
   `/var/lib/buildkit` state volume, `buildkitd.toml` naming the mirror
   for every registry) reachable from the daemon over a stable
   guest-internal channel (vsock dial to a fixed agent port, or a
   published loopback port — decide at implementation; must survive
   builder-container restarts).

2. **`/grpc` h2c endpoint on the unix socket.** The daemon's HTTP
   layer is hand-rolled HTTP/1.1; `/grpc` needs HTTP/2 prior-knowledge
   (h2c) framing: HEADERS/DATA/SETTINGS/PING/WINDOW_UPDATE, HPACK.
   Bounded but real work — evaluate `h2`/`hyper` crates vs a minimal
   framer; the API server must not regress HTTP/1.1 paths.

3. **Transparent `/session` proxy.** Session bytes are end-to-end
   gRPC between buildx and buildkitd — a pure byte pipe needs no
   parsing. This carries build context, secrets and auth unchanged.

4. **SolveRequest exporter rewrite.** Parse gRPC frames (5-byte
   prefix + protobuf) far enough to rewrite `SolveRequest` exporter
   attrs: `type=docker`/`type=image` without push →
   `type=image,"name=<mirror-repo>/<requested-tag>",push=true,
   registry=<mirror>`. Untagged builds get the archive-convention
   config-digest name (existing retag logic). Multi-platform builds,
   attestations and annotations take the same path: the store keeps
   the index BuildKit pushes to the mirror as the image's root, with
   every platform and attestation in it (decided 2026-11-28).

5. **Result.** Image lands in the ctrs store via mirror ingest +
   retag — compressed blobs, content dedup, no docker-archive tar,
   no `/images/load`. Expected to remove most of the ~0.8–1.5 s
   export+send+import delta measured on W7; residual vs true
   docker-driver is export serialization + push protocol overhead.
   A manifest root keeps the `config.digest` annotation BuildKit's
   exporter gives the image it makes, which `docker save` writes
   (2026-11-29); the classic builder's images have none, as on Docker.
   The rewritten request asks BuildKit for compatibility version 0.15,
   the one dockerd's BuildKit v0.30 builds at, unless the client names
   one: the export then uses Docker media types unless attestations or
   annotations need OCI ones, and attestation manifests are image
   manifests rather than OCI artifacts, as Docker stores them
   (2026-11-29).

What the mirror holds lives exactly as long as the build that made it
(2026-11-29). A build's push repo carries its lease, the manifests and
tags BuildKit PUT, and the records they made; naming the result or
dropping the records removes all of it, so a long-lived daemon keeps
nothing per finished build. Each running build (a classic `/build`, or
a `/grpc` connection) also holds what the mirror shows it, because
BuildKit resolves a `FROM` when the build starts and fetches its layers
when a step needs them: an image another build replaces meanwhile keeps
those blobs, served under the repository they were shown in, until the
build ends.

## Risks / open questions

- gRPC/protobuf surface: SolveRequest exporter attrs are a
  `map<string,string>`; rewriting needs a small protobuf codec for
  exactly that message (hand-rolled varint is feasible; adding `prost`
  is heavier). Existing deps checked 2026-11-15: no `h2`, `prost`, or
  `tonic` anywhere; the API server is the handwritten `http.rs` (the
  `h12tiny` server pilot and its optional `hyper` fork were removed under
  CTRS-15, 2026-12-18) — the h2c framer is new code either
  way, which keeps the change additive behind the unix socket.
- buildx version drift: exporter attrs and session features vary by
  buildx release; the rewrite must fail closed (refuse the build with
  a clear error) rather than produce a wrong image.
- `--push`/`--output` builds must not be rewritten — only the
  `--load`/default-load docker-driver path.
- Builder lifecycle: the proxy target must exist before the first
  docker-driver build; lazy-start it like the managed builder does.
- Crash durability: mirror ingest is already atomic per blob; a
  failed push must leave no half-tagged image (retag only on success —
  existing behavior).

## Fallback

If the rewrite proves too fragile, option C (a real moby-worker
writing ctrs's store) is the only path to exact parity, and is
strictly larger. Status quo (documented structural gap, matched
`--driver dc` already shows ctrs ahead) remains the honest floor.

## Implementation protocol notes (verified 2026-11-15, buildx v0.22.0 / buildkit v0.35.0)

- `DialHijack("/grpc","h2c")` is an ordinary HTTP/1.1 `POST` with
  `Connection: Upgrade` + `Upgrade: h2c`, expecting `101`. The path is
  visible at HTTP/1.1 level — route on it; after 101 the conn is
  prior-knowledge h2c. Same for `/session`.
- `/grpc` conn: buildx is the gRPC **client**, buildkitd the server
  (Control service). Byte-pipe host↔buildkitd works; only the first
  SolveRequest needs MITM rewrite. h2 frame headers are 9 bytes;
  HEADERS payloads (HPACK) pass through untouched — never decode.
- SolveRequest (control.proto): `ExporterDeprecated`=3 (string),
  `ExporterAttrsDeprecated`=4 (map), `Exporters`=13 (repeated
  `Exporter{Type=1, Attrs=2 map<string,string>}`). gRPC frame =
  1B flag + 4B BE len + protobuf. Rewrite type `docker`/`image`
  without `push=true` → `type=image`, `name=<mirror push ref>`,
  `push=true`, `registry=<mirror>`. Unknown exporter options fail
  closed; multi-platform and attestation exports are stored whole.
- `/session` conn: buildx is the h2 **server** (session attachables);
  buildkitd reaches it via `session.Manager.HandleConn` →
  `grpcClientConn` (h2 **client**). HandleConn is in-process only —
  NOT exposed on buildkitd's TCP port. The bridge: byte-splice the
  `/session` conn to a `Control.Session` bidi stream
  (`rpc Session(stream BytesMessage)` on the same Control service)
  opened by our own minimal gRPC **client** to buildkitd TCP.
  `BytesMessage{data=1}` (tag 0x0A + varint). Roles align: buildkitd
  is h2 client on both legs, buildx h2 server — pure byte shuttle,
  no HPACK decode needed; only literal HPACK *encoding* for our
  request headers. Must implement h2 client flow control
  (SETTINGS/WINDOW_UPDATE/PING/GOAWAY/RST_STREAM) and grpc 5-byte
  prefixes.
- Transport: the managed builder container (`buildx_buildkit_ctrs-build0`)
  runs buildkitd with buildx's docker-container flags, so it listens on
  its unix socket alone. The daemon reaches it as buildx's
  docker-container driver does: each `/grpc` or `/session` connection is
  an internal exec of `buildctl dial-stdio` in the builder, its stdin and
  stdout spliced to a socket pair (`builder::dial`). While one is open
  the builder has a running exec, so the idle watch leaves it alone.
  `BuilderSnapshot`/`classify` compare `spec.cmd` with those flags, so a
  builder from before (which also listened on `tcp://0.0.0.0:1234`, where
  any container on the default bridge reached its API, CTRS-132) goes
  stale and is replaced at the next build once stopped.
- Ensure path: `builder::ensure_running(engine, say)` (make
  `pub(crate)`); call it lazily on first /grpc or /session conn.
- `/grpc` and `/session` conns must never be served by accident:
  unknown Upgrade values and non-builder engines keep current 404/426
  behavior; builder-not-running/foreign → actionable error, not hang.
