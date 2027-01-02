# Smol Studio headless shootout: macOS harness and quiet-Mac handoff (2026-12-18)

The Smol Studio benchmark was retired on 2027-01-01. This record describes
how the December harness, pins and functional smoke were verified on an
Apple M1 Max; **no scored cohort was run because the host was busy**.
`perf-gate-ready` returned 75 during the work (load average 7–12; an unrelated
`_smolrunners` Virtualization.framework VM and kache processes were active),
so timings below are descriptive smoke observations, not a result. The Linux
pilot ([initial](smol-studio-linux-initial-2026-12-17.md) and later Linux
cohorts, #107/#108) is separate and is never pooled with this Mac result.

## Pins verified at setup

| Input | Pin |
| --- | --- |
| ctrs release | `release-4a262b94b927e57da7f7b5b7a48a554fc6af72ed`; source SHA `4a262b94b927e57da7f7b5b7a48a554fc6af72ed` (main was 20 commits ahead with no diff under `crates/`, `xtask/`, `guest/`, `Cargo.toml` or `Cargo.lock`) |
| ctrs Darwin arm64 | `ctrs-aarch64-apple-darwin.tar.xz` SHA-256 `509bdb22eba03ed82601b2d3859903d63c49b6594470c23f9d35268ddb49533c`; `ctrs` executable SHA-256 `0f5f3d999fe580bbae103eb6e88f5e9c59e792838dce07b602d273020d4de257`; `ctrs 0.0.0, build 4a262b9`; entitlement `com.apple.security.virtualization` |
| ctrs guest | `ctrs-guest-aarch64.tar.xz` SHA-256 `a3d7662972ecf4a763a7ee6bf6f126e78702e4353cdc3c6c84a9d8eb2a4f87b0`; `Image` `67201a12...5b9b8fca`; `initramfs.cpio` `a697009d...2367624d`; `data.img` sparse-extent SHA-256 `dbfce996...c136899c` (1 TiB logical); guest kernel 6.18.58 |
| Studio donor | `smol-machines/smol-studio@d800ec81505c1bc47dc66c414fbdb1fee0ec09bb` (Cargo 1.0.5). Shipped v1.0.5 DMG tag resolves to commit `cb47c481362d5ca6d7bfbedccd0f4368c9b14738`, two commits behind the donor whose only changes are release workflows, README, Linux packaging inputs and `src/linux_install.rs`. |
| Studio package | `smol-studio-1.0.5-darwin-arm64.dmg` SHA-256 `d696861f0996577b9d525af63df28cd5287d01fbda6cfa8d35eb3dcb61fd0a54`; release checksum file SHA-256 `e48308069751b76105de06a9b533791244711ada16423a901a4225c12cb19f8e`; bundle version 1.0.5 |
| Studio binaries | `smol-studio` `a7f91863...bd3d805c`; helper `b01c4c7e...c0b0751f`; `smolvm` wrapper `0d4e8826...ed9a75b34`; `smolvm-bin` `5ed6d282...9df6fae8`; `smol`/`smol-bin` 1.41.3; `libkrunfw.5.dylib` `857e5fb7...11213422a0` (bundle output differs from the upstream input checksums because packaging re-signs/modifies binaries; the DMG checksum is the package-level pin) |
| Studio runtime | smolvm 1.41.3, smol 1.41.3, Docker Engine 29.10.0 (API 1.57, min 1.40), containerd v2.4.2, runc 1.5.3, guest kernel 6.18.67, driver overlayfs, installed defaults 4 vCPU / `MemTotal` 4,129,034,240 B (3,941 MiB) |
| Shared Docker client | Pin the Studio bundle's client for both arms: Docker CLI `29.10.0 build fdd4b8e` (`5b72c4c7...9d59fa13`), Compose v5.7.1 (`ac75b39a...de6a27e7`), buildx v0.39.0 (`fba3a74e...d33c5dd7e`). Each arm gets hard-linked regular plugin files in its own `DOCKER_CONFIG/cli-plugins`. |
| Identical image fixture | Studio bundle `engine-image.tar` (`docker:i-was-a-digest`), archive SHA-256 `4d925089...a58f6b`, config digest `sha256:7ab72471909dc8e9a6c18570365c6a0109f4c9a89e92e042d3cd5766a3ca0019`, 16 layer diff IDs (recorded in `bench/native/smol-studio-macos.pins.json`). Both engines independently verified the same config digest and diff IDs; their engine-local IDs differ (`ctrs` reports the config digest, Studio reports a store ID) and are not compared. |
| GNU tar fixture | `np-tar-pinned:latest` from `debian:bookworm-slim` arm64 manifest `sha256:2c7d65be...e464f`, config `sha256:c59f6dfd...db8de5`, one layer diff ID `sha256:dffde27e...182322`; GNU tar 1.34. The harness fetches pinned blobs into the same archive when `--fetch` is used. |

The full machine-readable pins live in
[`bench/native/smol-studio-macos.pins.json`](https://github.com/joshuarli/ctrs/blob/b4d6af8dce74228c3f2d36220749d8e811fb43ea/bench/native/smol-studio-macos.pins.json).

## Fork and fleet tracking

`laputa-systems/smol-studio` is now catalogued as a fork in Stuff:
`smol-studio = ["app", "rust", "fork"]` under `[repos."laputa-systems"]`,
with a `fleet/policy/buildlib.toml` exemption (upstream packaging, not
buildlib) and an `owned-tools.toml` `not_applicable` entry (bundled upstream
`smol`/`smolvm`, no owned installed command). The fork checkout is
`~/repos/laputa-systems/smol-studio` at `9683533231ac` with an `upstream`
remote. Fork head adds the Linux-only optional-GUI/`--headless` packaging
flag and the macOS-only temp-share fix; **the macOS arm uses the upstream
v1.0.5 app bundle's `Smol Studio.app/Contents/MacOS/smol-studio --prepare-containers`**.

## Isolation and harness

Implementation: `bench/native/smol_studio.py` (thin Studio adapter, pins,
registry fetch, workspace isolation), `bench/native/smol_shootout.py`
(reproducible invocation and compact cells), `bench/native/runner.py` and
`bench/native/ownership.py` extended for the `smol-studio` arm. The adapter:

- gives each arm scratch `HOME`, `DOCKER_CONFIG`, sockets, ports, data root and
  VM storage on the same APFS volume. ctrs uses `CTRS_DATA_DIR`,
  `CTRS_SOCKET`, `CTRS_STATE_DIR`, `CTRS_GUEST_DIR`, `CTRS_ROSETTA=off`;
  Studio uses `SMOLVM_DATA_DIR`, `HOME`, `DOCKER_CONFIG`.
- puts Studio's `SMOLVM_DATA_DIR` under a short `$HOME/.s/smsh/<hash>/v`
  because a deep VM path exceeds the 104-byte Unix socket limit (observed
  failure: `unix socket path ... is too long`).
- resolves the private Studio socket from `${DOCKER_CONFIG}/contexts/meta/*/meta.json`
  (`Name: smol`), verifies it is under that arm's VM data root and short
  enough, and addresses both endpoints explicitly with `DOCKER_HOST=unix://…`.
- checks endpoint identity (`Os`, `Arch`, server version) before timed work;
  `ownership.discover` counts the full host process tree: ctrs daemon plus
  `com.apple.Virtualization.VirtualMachine`, and Studio `smolvm-bin` (libkrun
  VM + Docker server) plus `smol-studio --watch-container-mounts`.
- runs one engine at a time; `Engine.stop()` stops only the owned workspace
  (ctrs SIGTERM; Studio `smolvm machine stop --name smol-studio-containers`
  and verified PID cleanup). No owner engine, default context, Docker socket,
  GUI, or VM store is touched.

### Findings that affect the quiet-Mac run

1. **Studio v1.0.5 plugin self-check mismatch.** The shipped DMG's
   `Contents/Resources/docker/manifest.json` `installed_sha256` values do not
   match the signed bundle binaries (`docker`, `compose`, `buildx`, etc.), so
   letting Studio install its own plugins ends in `Bundled plugins need
   attention` (`State::MissingTools`). The harness pre-seeds `DOCKER_CONFIG/cli-plugins`
   with hard links to the verified bundle plugins and no Studio ownership
   marker; Studio's `install_at` treats them as user-managed regular files and
   preserves them. Confirm whether ordinary Studio use hits this on a fresh Mac;
   it is a Studio packaging defect or intended preservation path, not a ctrs
   issue.
2. **Studio's shared VM mounts only `$HOME` at the same path.** Host bind
   sources outside isolated `HOME` are invisible in the guest (observed
   `/in/spec.json` ENOENT). Bind fixtures for both arms are therefore placed
   under each arm's scratch `HOME`. Runner W5/W12 bind fixtures under the repo
   `.work` tree will need a per-arm path under Studio's HOME (or that cell
   stays unscored) before running W5/W12 against Studio.
3. **ctrs boots its VM lazily.** `docker version`/`info` answer from the
   daemon before any Virtualization.framework process exists; the VM appears
   on the first image/container operation. The smoke `ready_s` is API
   readiness only, not VM boot. Define the scored fresh-root cell deliberately
   (API ready vs first VM use) and report both rather than comparing API-ready
   ctrs with Studio's prepared VM as if they were the same boundary.
4. Studio's prepare leaves two host processes (`smolvm-bin` and the mount
   watcher) after the CLI exits; both are now in ownership accounting. The VM
   and watcher share one data root and are stopped together.

## Functional smoke verified (not scored)

Run on the busy M1 Max (macOS 27.2.1 build 26B131; 10 cores; 64 GiB; ~87 GiB
free). `perf-gate-ready` failed before/after; the values are single busy-host
observations and carry no win/parity claim.

- Endpoint: ctrs API ready 0.03–0.05 s (server `Ctrs` 0.0.0, API 1.54,
  linux/arm64, overlayfs, 9 vCPU / 51.2 GiB installed defaults); Studio
  `--prepare-containers` 7.3–7.7 s (Docker Engine 29.10.0, API 1.57,
  linux/arm64, kernel 6.18.67, overlayfs, 4 vCPU / 3,941 MiB).
- Image load and content proof: both loaded the same archive and matched the
  16 diff IDs and raw config digest `sha256:7ab72471…`; local image IDs differ
  as expected. Both ran `--network none --pull never` `echo np-ok; uname -m`
  returning `np-ok`/`aarch64`.
- Warm/restart: stopped-restart preserved the loaded image content and a
  named volume (`keep`) on both. Single busy-host restart sample: ctrs
  ~0.11 s (VM stayed booted), Studio ~2.81 s; not a cohort.
- Bind identity (CTRS-250): 3 cycles × delete/recreate and rename/recreate
  with `spec.json` checked in-container, 0 failures on both.
- Tar correctness (CTRS-251): GNU tar 1.34 extracted directory trees on a
  host bind on both engines, exit 0, mode `755` preserved, no warnings.
- Compose/Buildx capability: both report Compose v5.7.1 and buildx v0.39.0;
  both built a context on the loaded base image and ran the output
  (`np-build-ok`) via `--load`.
- Process trees: ctrs daemon + Virtualization VM (~1.65 GB phys_footprint
  after first run); Studio `smolvm-bin` + mount watcher (~2.23 GB). Idle
  CPU/footprint/disk are implemented as the `idle` cell but not scored here.

## Limits of this preflight

Neither resource configuration produced scored pairs. W1–W9 were untested
on Studio, and the host paths for W5 and W12 needed relocation. The plugin
self-check mismatch was unconfirmed outside the isolated environment.
