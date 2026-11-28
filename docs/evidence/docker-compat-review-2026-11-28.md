# Docker replacement compatibility review, 2026-11-28

An owner-supplied source and evidence review of ctrs `4e1de56` and strudel `b64507b`. It seeds the [Docker replacement compatibility](../roadmap.md#campaign-docker-replacement-compatibility) campaign; its findings are source-derived until a lane reproduces them.

**No—I’m not confident that ctrs can fully replace OrbStack under your stated requirement today.** It has become a credible engine for substantial Docker workloads, and the earlier integration problems have been fixed. But I found concrete compatibility gaps, including Docker settings that can be accepted without their requested behavior being applied.

**Kubernetes is completely outside this assessment.** None of my objections require bringing it back.

I reviewed current ctrs at [`4e1de56`](https://github.com/joshuarli/ctrs/commit/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905) and strudel at [`b64507b`](https://github.com/joshuarli/strudel/commit/b64507bf1ae423ef21f69f5edc01c7185b4d6110), including implementation, tests, recorded results, and upstream buildx/BuildKit behavior. This was a source and evidence review; I did not run new native Mac workloads.

My recommendation is to **keep developing ctrs, make Docker compatibility the next primary milestone, and retain OrbStack as a fallback until that milestone passes.**

## What has genuinely improved

The previous review’s most urgent complaints have been addressed properly.

The reconciliation restored gzip defaults, Fsync, and the 250 ms refusal TTL; removed the rejected kernel and transport experiments from production; preserved H3; and added meaningful compression regressions. It also recovered the missing high-compression test as an explicitly labelled deterministic equivalent. That is a good response to the earlier integration problem. [Reconciliation](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/docs/evidence/main-reconciliation-2026-11-23.md#L1-L96)

The reconciled Mac build has substantial execution evidence:

- **509 end-to-end checks passed, zero failed, zero skipped.**
- Smoke tests passed.
- Watch recovery and the inode-bound test passed.
- Both classic build and default buildx load successfully built and ran the 2 GiB compression-regression payload.
- Explicit zstd rejection was exercised. [Exact build and results](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/docs/evidence/main-reconciliation-2026-11-23.md#L98-L139)

That result belongs to `b5ec34b`. I checked the subsequent changes: there are no Rust runtime changes under `crates/` between that build and current `main`; the relevant later changes concern build tooling and test infrastructure. The old SHA therefore does **not** make the result worthless. The [latest CI run is also green](https://github.com/joshuarli/ctrs/actions/runs/46173295925).

However, **509 passing checks establish the behavior those checks cover. They do not establish the complete Docker contract.** The gaps below are examples of behavior that the existing suite misses.

## 1. The biggest blocker: accepting Docker options without honoring them

This is what most strongly prevents me from recommending an unrestricted replacement.

### Resource and namespace settings

The container-create resource parser implements memory limits, CPU quota/period, CPU shares, and PID limits. But it does not handle several other ordinary Docker settings, including:

- CPU affinity: `CpusetCpus` / `CpusetMems`.
- Memory reservation and swap controls.
- PID and IPC namespace modes.
- Several other namespace and cgroup configuration fields.

The request is parsed into unrestricted JSON, selected fields are extracted, and successful creation returns an empty warnings list. For PID and IPC modes, the guest implementation independently confirms the problem: it unconditionally creates new PID and IPC namespaces. [Resource parser](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/api.rs#L1442-L1465) · [Create mapping](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/api.rs#L1590-L1655) · [Namespace creation](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs-init/src/linux/container.rs#L312-L318)

Consequently, requests such as “restrict this container to these CPUs” or “share this other container’s IPC namespace” do not have an implementation path that delivers the requested result.

These need tests that examine the effect:

| Request | What a meaningful compatibility test checks |
|---|---|
| CPU affinity | The process’s actual permitted CPU set |
| Shared PID namespace | Namespace identity and process visibility |
| Shared IPC namespace | Actual communication through shared IPC objects |
| Memory reservation/swap | Relevant cgroup configuration and behavior |
| Container update | The changed setting takes effect on the running container |

Merely checking that `docker run` succeeds cannot qualify these features.

### Custom security profiles

The engine stores `SecurityOpt` and reports it in inspection output. Its implementation recognizes the special `seccomp=unconfined` and `no-new-privileges` forms, but I found no path that parses and applies a caller-supplied custom seccomp profile, nor validation rejecting that unsupported request. [Security option implementation](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/engine.rs#L306-L319)

That is a serious compatibility concern: a caller can believe a particular policy is active because the request succeeded and inspection repeats it.

The necessary test is straightforward: supply a profile that denies a harmless chosen syscall, execute that syscall, and compare the observed result with the reference engine.

There are also deliberate ctrs security-policy differences at the VM boundary. Those can be reasonable product decisions, but they belong in an explicit compatibility contract. They cannot disappear behind an unrestricted parity claim. [Documented policy](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/docs/security.md#L69-L94)

### Logging drivers

This is an especially clear example.

`LogConfig::from_host` accepts arbitrary logging-driver names. A request for `syslog` is preserved and shown as `syslog`, but the logger uses local storage for every driver except `none`. The logger construction has no remote-driver sink. There is even a unit test asserting that a syslog configuration is accepted and readable locally. [Configuration handling](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/logfile.rs#L76-L104) · [Actual logger](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/logfile.rs#L239-L254) · [Existing test](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/logfile.rs#L648-L663)

Docker’s dual-logging behavior retains a local cache while using the selected logging driver. A syslog driver must actually deliver records to the syslog destination. Local readability alone does not provide that behavior. [Docker Docs](https://docs.docker.com/engine/logging/dual-logging/)

A Compose stack with a remote logging configuration could therefore appear healthy while failing to deliver its logs.

**This class of problem should be the next priority.** An explicit unsupported-feature error is a useful immediate repair. It is still a missing feature under your full-parity requirement; it should remain open until implemented and qualified.

## 2. Buildx works in important cases, but full buildx compatibility is not established

There is real BuildKit integration here. Ctrs does not try to implement Dockerfile execution itself. It manages BuildKit and bridges the required protocols.

The complexity lies in adapting BuildKit’s results into ctrs’s own image store—and that adaptation has specific holes.

### The default builder and `docker-container` builder need separate qualification

The main end-to-end build section explicitly creates a builder using:

```sh
--driver docker-container --driver-opt default-load=true
```

It then runs builds with that builder selected. Those checks are useful, but they do not qualify every path through ctrs’s default Docker-driver bridge. The W7 measurements and compression regression do exercise particular default-driver builds, so default-driver support is real; its coverage is simply narrower than “buildx works.” [Build test setup](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/tests/e2e.sh#L816-L850)

### I found a specific likely failure in the default-driver exporter translation

Here is the source-level chain:

1. Buildx’s Docker driver converts image exports to the Moby-specific `moby` exporter. An untagged default build has no image-name attribute. [Upstream default export construction](https://github.com/docker/buildx/blob/v0.38.0/build/opt.go#L397-L445) · [Moby conversion](https://github.com/docker/buildx/blob/v0.38.0/build/opt.go#L543-L554)
2. Ctrs rewrites these exports only for a supported, named, non-push case. It skips rewriting when the name is missing, `push=true`, or an unsupported attribute is present. [Ctrs conditions](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/buildgrpc.rs#L645-L700)
3. When rewriting is skipped, ctrs forwards the original request unchanged. [Forwarding](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/buildgrpc.rs#L905-L920)
4. Standalone BuildKit does not implement the `moby` exporter. [Pinned BuildKit implementation](https://github.com/moby/buildkit/blob/v0.35.0/worker/base/worker.go#L611-L644)

That gives a concrete reason to expect trouble with **untagged default-driver builds and default-driver `--push`**, among other combinations.

I have **not reproduced those failures on a running ctrs engine**, so I am distinguishing this source-derived finding from a newly measured runtime failure. But it is a much more specific concern than a generic request for additional tests.

A separately selected `docker-container` builder uses different exporter behavior. This finding does **not** mean every buildx push or multi-platform build is broken.

### The local image store has explicit modern-Docker compatibility limits

The ARM64 qualification suite builds a two-platform OCI archive with provenance disabled, then **requires local loading of that archive to fail**. That is an intentional limitation in the current test contract. [Export/load checks](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/tests/arm64-build.sh#L762-L787)

The mirror also selects one runnable platform from an image index and skips attestation descriptors. Ordinary image push reconstructs a single config-and-layers manifest. That does not implement preservation of the full multi-platform index and its provenance/SBOM relationships through local load, tag, save, and push. [Mirror selection](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/mirror.rs#L611-L635) · [Push implementation](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs-image/src/registry.rs#L953-L1004)

The comparison needs care: Docker’s old classic image store also has limitations here. But current Docker documentation describes local multi-platform images and attestations as supported by the containerd image store, which is the default for fresh Engine 29+ installations. Your parity target therefore needs to name the reference version and image-store configuration. [Docker Docs](https://docs.docker.com/engine/storage/containerd)

A successful runnable image does not prove that all requested build metadata survived.

### Other build features need evidence, rather than assumptions

I would require explicit end-to-end coverage for:

- Build secrets and SSH forwarding.
- Registry authentication across the relevant build paths.
- Local, registry, and inline cache export/import.
- Additional/named build contexts.
- Bake.
- Compose builds.
- Provenance, SBOM, annotations, and multi-platform round trips.
- Cancellation and builder restart during these operations.

Some may already work because BuildKit supplies the underlying capability. The unanswered question is whether ctrs’s session bridge, exporter translation, image ingestion, and lifecycle preserve it. **These are qualification gaps, not a claim that every listed feature is unsupported.**

## 3. Compose support is real, but “full Compose parity” needs a broader contract

The existing tests exercise a real nginx/Redis Compose project with:

- `up`, `ps`, `exec`, and `down -v`.
- Published ports and service DNS.
- Bind mounts and named volumes.
- Dependency ordering.
- Cleanup that preserves an unrelated container.

The W1 application fixture also uses health-gated dependencies, including `service_healthy`. So it would be inaccurate to describe Compose support as merely connecting to the socket. [Compose end-to-end checks](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/tests/e2e.sh#L733-L758) · [W1 fixture](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/bench/native/fixtures/w1/compose.yaml)

What I did not find is a comprehensive qualification matrix for the combinations that make real projects difficult:

| Compose area | Additional behavior to prove |
|---|---|
| Startup and jobs | `up --wait`, health failures, one-shot dependencies, exit propagation |
| Project changes | Recreate/no-recreate, scaling, profiles, changed configuration |
| Build | `up --build`, build secrets, SSH, cache import/export, additional contexts |
| Files | File-based secrets/configs, permissions, read-only behavior |
| Development | `develop.watch` sync/rebuild/restart, atomic saves, bursts |
| Persistence | External resources, named-volume state, restart and restore |
| Failure handling | Client cancellation, daemon restart, partial project creation |

Many Compose features are implemented in the **real Compose client**, which ctrs already uses. You do not need to write another Compose implementation. You do need to prove that the Engine API behavior the client depends on is correct—especially when Compose exposes one of the silently ignored settings above.

Also, **ordinary file-based Compose secrets are not Docker Swarm secrets**. Docker documents Compose’s file secrets as bind-mounted files. Missing Swarm endpoints would not, by itself, demonstrate that those Compose secrets fail. [Docker Docs](https://docs.docker.com/compose/how-tos/use-secrets/)

I would also add real **Testcontainers** and **Dev Containers** acceptance workloads. Ctrs has accommodations for those use cases, but I did not find a broad executable compatibility suite for them. They are valuable because they exercise combinations of API behavior that hand-written CLI smoke tests often miss.

## 4. Filesystem and operational readiness still constrain replacement

Your earlier filesystem concern remains relevant.

The current roadmap still records the full-bind W12 loss: approximately **1.30× workflow time, 2.11× install time, and 4.16× verification time**, with mixed and volume layouts near parity. The sync-to-volume experiment remained a screen; no replacement transport was built. [Current decisions](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/docs/roadmap.md#L35-L44)

The README’s recommendation to put dependency trees in named volumes is practical. It can make selected projects work well. It does not remove the requirement to behave correctly and acceptably when an existing project uses full bind mounts.

There are also concrete mount-semantic gaps: the current parser does not interpret bind propagation or volume subpaths in the corresponding Docker mount options. [Mount mapping](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/crates/ctrs/src/daemon/api.rs#L1199-L1246)

For replacement confidence, I would want a frozen build to complete a practical operational qualification:

- Run your actual projects through normal development sessions.
- Survive Mac sleep/wake, engine restart, and interrupted client operations.
- Preserve database and named-volume contents across the promised failure cases.
- Export and restore important state.
- Recover cleanly from partial builds, pulls, and disk exhaustion.
- Complete the existing long reliability requirement without unexplained errors or growth.

The roadmap still has the long reliability and durability qualification open, and the reconciled native Linux runtime qualification is also pending. [Status and sequence](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/docs/roadmap.md#L5-L28)

These are separate from performance leadership. You can have a useful replacement before beating OrbStack in every benchmark, but you need dependable compatibility and state handling before relying on it as your only engine.

## 5. Strudel is useful—mainly for its architectural lesson

I looked at the actual current entrypoint, rather than judging it from the older classes still in the tree.

Strudel’s final architecture boots **one persistent smolvm guest containing real `dockerd`**, forwards its Docker socket, and lets Docker implement container lifecycle, networking, volumes, and BuildKit. The bootstrap places Docker’s data on persistent storage and waits for `docker info` before declaring readiness. [Entrypoint](https://github.com/joshuarli/strudel/blob/b64507bf1ae423ef21f69f5edc01c7185b4d6110/Sources/EngineDaemon/main.swift#L39-L67) · [Docker guest bootstrap](https://github.com/joshuarli/strudel/blob/b64507bf1ae423ef21f69f5edc01c7185b4d6110/Sources/Runtime/DockerHostVM.swift#L53-L108)

That exposes the central tradeoff:

| Architecture | Compatibility responsibility |
|---|---|
| Strudel’s final design | Inherit Docker semantics; implement the Mac/VM integration correctly |
| Ctrs | Implement Docker Engine semantics plus the Mac/VM integration |

Ctrs’s approach gives you more control over runtime behavior, footprint, and performance. It also carries the burden of reproducing the long tail of Docker semantics. Removing Kubernetes is sensible scope control, but it does not substantially reduce that Docker compatibility burden.

### What I would borrow

Strudel’s Compose acceptance document has useful, explicit contracts:

- A socket existing is insufficient; the API must be responsive.
- Socket forwarding must preserve streaming, close, and error behavior.
- The guest must see the bind source the client intended.
- Build outputs must land in the same image store used to create containers.
- Build cache and volume state must survive restart.
- Recovery must not report containers running when the backend lost them.
- Project cleanup must leave unrelated state alone. [Acceptance contracts](https://github.com/joshuarli/strudel/blob/b64507bf1ae423ef21f69f5edc01c7185b4d6110/Tests/IntegrationFixtures/compose/README.md#L101-L138)

Some of those are already covered more thoroughly in ctrs. I would compare the contracts against current tests and adopt only missing cases.

### What I would leave behind

Strudel requires a predeclared project share and fixed VM port mappings; dynamically selected published ports do not cross the VM boundary. Those are substantial limitations for modern Docker workflows. [Documented boundaries](https://github.com/joshuarli/strudel/blob/b64507bf1ae423ef21f69f5edc01c7185b4d6110/README.md#L115-L139)

I would **not revive strudel or transplant its backend into ctrs on the strength of this review**. Its useful contribution is an explicit description of host-boundary correctness and a reminder of how much compatibility real Docker supplies.

If immediate broad Docker compatibility became more important than maintaining a custom engine, using Docker underneath would be an architectural option. That would be a major change to ctrs’s purpose and current no-dockerd dependency contract, not a small optimization.

## Where I would steer now

The next milestone should be:

> **A stock Docker client can request the relevant feature, and the resulting behavior matches the chosen Docker/OrbStack reference.**

That is a more useful next target than another collection of performance improvements.

I would prioritize:

1. **Eliminate silent semantic mismatches.** Resource settings, namespaces, security options, logging, and mount options.
2. **Qualify both buildx driver paths.** Reproduce the default-driver exporter cases first.
3. **Decide and implement the required image-index and metadata behavior.**
4. **Run a broader Compose/client ecosystem suite.**
5. **Complete an actual replacement trial with your projects and recoverable state.**
6. **Then continue performance leadership work against the remaining losses.**

The new crabc requests for huge pages, NUMA, alternate page sizes, and scheduling investigations may be useful. Several explicitly concern capabilities OrbStack also lacks. They should not outrank ordinary Docker options that currently succeed without taking effect. [Latest requests](https://github.com/joshuarli/ctrs/blob/4e1de5637bd61ad9be5c4ca13bb94b10ccc62905/TODO.md#L48-L81)

**I’m optimistic about ctrs becoming your replacement. I would currently qualify it for selected, tested workflows—not certify it as a full Docker replacement.**

## Suggested follow-up prompt

Make Docker replacement compatibility the next ctrs milestone. Kubernetes remains explicitly excluded and must not return.

The goal is that stock Docker CLI, buildx, and Compose perform the relevant Linux-container workflows with correct observable behavior. Passing existing performance workloads or returning success is insufficient.

Start from current main; the reviewed checkpoint was 4e1de5637bd61ad9be5c4ca13bb94b10ccc62905. Read AGENTS.md, docs/roadmap.md, the reconciliation evidence, and the current implementation. Preserve the accepted default reconciliation and H3 work. Honor the current host-work pause while doing useful source, test, and planning work.

### 1. Establish a concrete compatibility contract

Use the existing roadmap and test infrastructure. Record the Docker CLI, Compose, buildx, BuildKit, reference Docker engine/image-store configuration, and ctrs build identities.

Inventory relevant Engine API behavior at the field and operation level, including create/update resources, namespaces, security options, logging, mounts, networking, image operations, and build exports. Do not infer complete support from routed endpoints or a large passing-test count.

Distinguish implemented-and-verified, implemented-but-unqualified, unsupported, and accepted-with-wrong-behavior. Intentional refusals remain missing features under the replacement goal. Do not silently broaden exclusions beyond the agreed scope.

### 2. Fix silent semantic mismatches first

Investigate and reproduce:

- CPU affinity, memory reservation/swap, and other unhandled resource controls.
- PID/IPC and related namespace modes.
- Custom SecurityOpt profiles.
- Remote logging drivers accepted while records are only stored locally.
- Bind propagation and volume subpaths.

For each, compare actual effects against the reference engine. Check CPU masks, namespace identity, denied syscalls, delivered log messages, and mounted contents/behavior.

Immediately make unsupported non-default behavior-changing requests fail clearly while implementing parity. Do not claim that refusal completes the feature. Avoid a blanket unknown-JSON-field rejection that breaks harmless/default fields or version negotiation.

### 3. Qualify buildx’s distinct paths

Test the default Docker driver separately from an explicit docker-container builder, using isolated client configuration and owned endpoints.

Start with tagged and untagged default builds, --load, --push, annotations, multiple outputs, and OCI exports. Reproduce the suspected path where rewrite_solve skips a Moby exporter and forwards it unchanged to standalone BuildKit.

Verify resulting image contents, tags, architecture, metadata, and registry artifacts. Cover secrets, SSH, authentication, named contexts, cache export/import, Bake, cancellation, and builder restart. Do not assume session forwarding alone establishes compatibility.

Treat local multi-platform indexes, provenance, and SBOM preservation as explicit capabilities. Current successful export followed by deliberately rejected load is not full local image-store support. Do not silently flatten requested artifacts into one runnable image.

### 4. Expand real Compose and client qualification

Retain existing tests and add missing behavior rather than duplicating basic smoke coverage.

Exercise up --build --wait, healthy/unhealthy and completed-job dependencies, recreate, scaling, profiles, exit propagation, file secrets/configs, development watch actions, external resources, and restart/interruption cases.

Run representative Testcontainers and Dev Containers workloads and the owner’s actual development stacks. Use Docker/OrbStack as behavioral references. Preserve exact failure evidence.

Ordinary Compose file secrets are distinct from Swarm secrets; Kubernetes is irrelevant to these tests.

### 5. Borrow narrowly from strudel

Review its current DockerHostVM entrypoint and Compose acceptance contracts. Its final design runs real dockerd in a persistent smolvm guest, which explains its inherited Docker semantics.

Adapt missing tests for API readiness, socket streaming/error propagation, bind-source identity, build-result locality, cache/volume persistence, and recovery truthfulness.

Do not revive its backend, introduce a hidden dockerd fallback, duplicate ctrs coverage, or inherit its fixed-port and single-share restrictions.

### 6. Close a replacement milestone before claiming readiness

On a frozen candidate and available authorized hosts, run the relevant integration suites and a practical trial covering normal project use, restart, sleep/wake, interrupted operations, persistence, export/restore, cleanup, and long reliability.

Keep compatibility readiness separate from performance leadership. Preserve full-bind losses and other outstanding performance limitations.

Deliver focused fixes, meaningful differential tests, and one concise current compatibility table. Report exactly what is verified, what still fails, and what remains untested. Update the README so its compatibility wording points to that evidence.

Do not substitute exotic guest features or another broad performance sweep for closing ordinary Docker behavior gaps.
