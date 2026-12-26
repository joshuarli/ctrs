# AGENTS.md

`make clean` removes the checkout's ordinary `./target` directory and refuses files or symlinks at that path.

Router for ctrs development. ctrs is a headless, Docker Engine API
compatible container engine for macOS (Virtualization.framework guest) and
Linux (namespaces/cgroups directly). Keep this file short; detail lives in
`docs/`.

## Roadmap

[docs/roadmap.md](docs/roadmap.md) holds all current and future work; its Status is the resume point.

## Commands

```sh
cargo check --workspace            # fast type check
cargo test --workspace             # unit/integration suite
conformance/smoke.sh               # engine round-trip (boots the VM)
conformance/run.sh                 # API conformance fixtures (plan runner)
tests/e2e.sh                      # Docker CLI e2e against a running engine
CARGO_ENCODED_RUSTFLAGS="" cargo xtask all   # guest assets + signed host binary
```

## Verification

- `make test` = `make test-rust` (workspace `--lib --tests`) + `make test-bench` (benchmark manifest
  and Python unittest discovery, 559 tests); CI runs it in `macos` (PRs). Costs on a busy M-series
  Mac (load 14-24): cold 4m41s, warm 50s-1m52s; the Python half about 40s. ctrs-init is
  Linux-only, so macOS runs 0 of its ~80 tests: CI `linux-musl` (x86_64, ARM64) runs them as root; the ARM64 musl test binary passed 78 tests in a root container on tmpfs.
  `make test-bench` sets `TMPDIR` to `.work/tmp` itself. The Linux `benchmark-harness` job runs the
  same 426 tests and skips the 15 that need native ARM64 macOS (`durable_job` launches, kqueue, counters).
- `make lint` (conflict-marker lines in tracked text files, then `cargo check` on all targets with warnings denied): clean on macOS and the aarch64 musl
  target since `8681103`. 28s warm. CI does not run it.
- CLI help: `crates/ctrs/tests/help.rs` (offline top-level and per-command help, footer). `ctrs CMD --help`
  prints ctrs's stub for Docker routes; use `docker CMD --help` for Docker's options. Other flags and exit codes:
  none (`docker::tests::delegates_argv_and_env_to_a_stub_docker` covers delegation only). API: `daemon::api` and `daemon::http` unit tests; `conformance/run.sh` and
  `tests/e2e.sh` need a running engine (Needs environment; no CI job).
- `vm.json`: `config::tests::vm_json_round_trip`. Image records, blobs, archives: `ctrs-image`
  store and archive tests. Container records: `daemon::engine::record_compat_tests` (round trip, older records, unknown fields).
- Host/guest wire: `ctrs-proto::tests::round_trip`, `rejects_oversized_unknown_and_truncated`.
- Layer and `docker cp` extraction, isolation: `ctrs-init` `layers::tests` and `copy`/`inroot`
  tests (CI `linux-musl`); symlink-entry xattrs: `layers::tests::symlink_entry_xattrs_do_not_follow_the_link`. Privileged `tests/linux-host.sh`, `tests/kernel-features.sh`, `tests/slow-reader.sh`,
  `conformance/smoke.sh`, `isolation.sh`, `seccomp`: Needs environment (VM or privileged
  Linux container; no CI job). `arm64-compat` (QEMU) runs `tests/arm64-build.sh` cases.
- Test tiers: Rust unit/integration and Python offline harness run by `make test` (warm 50s–1m52s); conformance and CLI e2e require a running engine. Empty conformance selections fail and are tested offline.
- Performance: `bench/native/pyramid.py` (`check`, `run --tier edit|change`) over the workloads in
  `docs/roadmap.md`; hot paths are container lifecycle, image pull and bind IO.
  Scenario and full tiers need a named workload and an engine.
- `bootstrap/buildlib-tasks` runs an XSH script on the runtime and Buildlib modules its lock pins.

## Hard invariants

- Local Unix socket only; no remote TCP control plane.
- Existing `ctrs run`/`ps`/… delegate to the external `docker` CLI with
  `DOCKER_CONTEXT` stripped until each native replacement qualifies.
  The accepted `ctrs client` campaign implements an independent client of
  public Docker protocols, with Docker as a test oracle and no Docker CLI
  fallback; keep stock-client engine tests. See the roadmap for parallel
  ownership and cutover gates. Do not silently create/edit Docker contexts
  or change the user's selected endpoint/builder.
- macOS: ad-hoc signed binary with the
  `com.apple.security.virtualization` entitlement. Linux: agent runs as
  root on the host kernel. No QEMU/runc/dockerd dependency.
- On-disk formats (`vm.json`, image/container records) and the host↔guest
  wire protocol are stable contracts.
- Apache-2.0; the guest kernel is a separate GPL-2.0-only work.
- No desktop window, menu-bar app, updater, or Kubernetes surface — these
  were deliberately deleted and must not return.

## Map

| Topic | Doc |
| --- | --- |
| Build, run, layout, verification | `docs/development.md` |
| Docker compatibility table (per operation and field) | `docs/compatibility.md` |
| Native `ctrs client` results, per command and cell | `docs/client-compatibility.md` |
| Code map, delegation audit, verification map | `docs/architecture.md` |
| Guest firewall (nftables) semantics and fixtures | `docs/firewall.md` |
| Threat model, seccomp differential, failure harness | `docs/security.md` |
| Optional launchd user service | `docs/launchd.md` |
| Optional OpenRC service (Linux host) | `docs/openrc.md` |
| Install, uninstall | `docs/install.md` |
| Third-party SBOM | `docs/third-party.md` |
| Dated slice decisions (append-only) | `docs/decisions.md` |
| Docker-driver buildx design (W6/W7 gap) | `docs/buildkit-driver.md` |
| Bind-mount change-notification design (proposal) | `docs/design-bind-notify.md` |
| Evidence: firewall qualification (adapter removed, CTRS-15) | `docs/evidence/crabtables.md` |
| Evidence: gate B | `docs/evidence/gate-b.md` |
| Evidence: h12tiny HTTP pilot (removed, CTRS-15) | `docs/evidence/http.md` |
| Evidence: networking/vzNAT | `docs/evidence/net.md` |
| Evidence: registry client pilot | `docs/evidence/registry.md` |
| Evidence: security qualification | `docs/evidence/security.md` |
| Evidence: defaults reconciled with decisions (2026-11-23) | `docs/evidence/main-reconciliation-2026-11-23.md` |
| Release prep (artifact manifest) | `docs/evidence/release.md` |
| Experiment: smolvm-network analysis | `docs/experiments/smolvm-network.md` |
| Experiment: microVM isolation research | `docs/experiments/microvm-isolation.md` |
