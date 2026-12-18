# Smol Studio headless shootout: macOS harness and quiet-Mac handoff (2026-12-18)

This is the owner-triggered [macOS spike](../roadmap.md#smol-studio-headless-shootout)
handoff. The harness, pins and functional smoke are built and verified on an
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
[`bench/native/smol-studio-macos.pins.json`](../../bench/native/smol-studio-macos.pins.json).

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

## Quiet-Mac runbook

From the canonical `ctrs` checkout on the quiet Apple Silicon Mac (no GUI,
no owner engines, no default context edits). Keep the host otherwise idle;
`perf-gate-ready` must exit 0 before and after a scored run.

```sh
cd ~/repos/joshuarli/ctrs
git fetch origin

# 1. Fetch and checksum-verify every pinned input (adds the debian tar fixture)
python3 bench/native/smol_shootout.py pins --dir .work/tmp/smol-studio-pins --fetch

# 2. Host facts and quiet gate
python3 bench/native/smol_shootout.py host-facts
perf-gate-ready; echo "pre gate=$?"

# 3. Functional preflight (private endpoints, content proof, restart,
#    bind identity, GNU tar, Compose/Buildx). Use --bind-cycles 300 for the
#    full CTRS-250 acceptance stress.
python3 bench/native/smol_shootout.py smoke \
  --pins-dir .work/tmp/smol-studio-pins --bind-cycles 15 \
  --out .work/tmp/smol-shootout/smoke-$(date +%Y%m%d)

# 4. Installed-default cohort (no CTRS_CPUS/CTRS_MEMORY_MIB; Studio defaults)
python3 bench/native/smol_shootout.py bench \
  --pins-dir .work/tmp/smol-studio-pins --cohort installed-default \
  --pairs 10 --cells fresh-root,stopped-restart,warm-lifecycle,idle \
  --out .work/tmp/smol-shootout/installed-default-$(date +%Y%m%d)

# 5. Matched-resource cohort: ctrs CTRS_CPUS=4 and CTRS_MEMORY_MIB=4888
#    (4 vCPU; 4888 MiB ceiling = 3938 MiB Studio-reported guest MemTotal
#    plus the 950 MiB ctrs guest reserve). Studio uses its 4 vCPU / 4096 MiB
#    installed configuration. The driver records identity per pair and
#    excludes any pair whose NCPU differs or MemTotal ratio > 1.01.
python3 bench/native/smol_shootout.py bench \
  --pins-dir .work/tmp/smol-studio-pins --cohort matched \
  --pairs 10 --cells fresh-root,stopped-restart,warm-lifecycle,idle \
  --out .work/tmp/smol-shootout/matched-$(date +%Y%m%d)
perf-gate-ready -1; echo "post gate=$?"
```

Runner cells after `smoke` passes and fixtures are prepared:

```sh
export NP_SMOL_PINS_DIR=$PWD/.work/tmp/smol-studio-pins
export NP_SMOL_SHOOTOUT=1
# below are expanded from the pins file by the same adapter; set explicitly:
export NP_CTRS_BIN="$NP_SMOL_PINS_DIR/ctrs/extracted/ctrs-aarch64-apple-darwin"
export NP_CTRS_GUEST_DIR="$NP_SMOL_PINS_DIR/ctrs/guest"
export NP_DOCKER="$NP_SMOL_PINS_DIR/studio/app/Contents/Resources/docker/bin/docker"
export CTRS_GUEST_DIR="$NP_CTRS_GUEST_DIR"
python3 bench/native/runner.py prepare --engines ctrs,smol-studio
# installed-default: ctrs product defaults vs Studio shipped defaults
python3 bench/native/runner.py baseline --case W1 --a ctrs --b smol-studio \
  --resource-lane installed-default --pairs 10 --max-pairs 16
# matched: ctrs matched to Studio's reported 4 vCPU / guest MemTotal
python3 bench/native/runner.py baseline --case W1 --a ctrs --b smol-studio \
  --resource-lane matched --pairs 10 --max-pairs 16
```

Order from the roadmap: W1 Compose health, W5 bind vs volume I/O and verified
watch delivery, W6/W7 uncached and incremental build/load/runnable output, then
W2 port latency, W3 durable Postgres restart, W8 local-registry pull, W9
concurrent build/test. Use `--pair-quiet-load 4`/`--max-pairs 16` for scored
cells; keep raw JSONL, failures, skips and gate receipts. The runner's W5/W12
bind-source paths need relocating under each arm's isolated HOME for the
Studio arm (finding 2); leave those cells unscored if not addressed. OrbStack
is optional as a separately labelled third arm.

## What remains unverified

- No scored cohorts (installed-default or matched) were run; no paired ratios,
  confidence intervals, parity verdict, or recommendation is claimed here.
- Runner W1–W9 fixtures were not prepared or run on Studio; bind-path
  relocation (finding 2) is required before W5/W12 bind cells.
- The shipped Studio DMG plugin self-check mismatch (finding 1) needs
  confirmation on an ordinary non-isolated Mac and an upstream decision.
- `--idle-seconds` default 30 s per arm per pair makes the idle cell long; the
  quiet-Mac operator may shorten it only by labelling the cell as a short
  sample, or keep 30 s and budget the wall time.
