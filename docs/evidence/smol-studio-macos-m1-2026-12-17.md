# Smol Studio macOS comparison on Apple M1 (2026-12-17 PT)

This is the compact first-pass comparison from the
[macOS headless shootout handoff](smol-studio-macos-handoff-2026-12-18.md).
It is not the full W1–W9 shootout. The installed-default cohort completed
10 interleaved pairs on one quiet Apple M1 Mac. The runner recorded no
correctness failures in the 80 arm-cell samples, and the pre-run and
post-run `perf-gate-ready` checks passed. For the verified warm start,
exec, and remove fixture, ctrs took a median 54.1 ms and Studio 263.4 ms.
The median paired ctrs/Studio ratio was 0.208 with a 95% bootstrap
interval of 0.190–0.262.

No profiling, source-level attribution of the lifecycle gap, or energy
measurement was performed. These are product-path measurements for this
fixture on this host. They do not identify the mechanism, and they do not
cover general application or build performance.

## Conditions and correctness

- Host: macOS 27.2.1 build 26B131, Apple M1, 8 cores, 8 GiB physical
  memory, battery power at 82% at the first cohort start. `df` reported
  about 19 GiB free. The recorded load average was 1.76, 1.65, 1.82, and
  `perf-gate-ready` passed before and after each cohort.
- Inputs: harness revision
  `cf18c2bb53a7a0c41dd7310b55281d30c18a96d7`, the pinned ctrs release
  `release-4a262b94b927e57da7f7b5b7a48a554fc6af72ed`, Studio v1.0.5,
  Docker CLI 29.10.0, Compose v5.7.1, buildx v0.39.0, and the identical
  image fixture from the [handoff](smol-studio-macos-handoff-2026-12-18.md).
  Every fetched pin matched its recorded checksum. Each engine used private
  roots, endpoints, Docker configuration, and state. One engine ran at a
  time.
- Live identities: ctrs server 0.0.0, API 1.54, overlayfs. Studio Docker
  Engine 29.10.0, API 1.57, guest kernel 6.18.67, overlayfs. Both
  endpoints were Linux arm64.
- Installed defaults are not matched resources. ctrs reported 7 vCPUs.
  Its API-reported memory was 6,871,947,672 bytes before VM use in the
  `fresh-root` and `stopped-restart` cells, and 6,716,788,736 bytes after
  VM use in the `warm-lifecycle` and `idle` cells. Studio reported 4
  vCPUs and 4,129,034,240 bytes throughout.
- Functional preflight passed on both engines. It checked the pinned image
  diff IDs and config digest, container output and architecture, persisted
  volume data and image content across restart, 15 bind identity cycles
  covering two modes, GNU tar extraction and modes, Compose and Buildx
  versions, and a Buildx build whose output ran successfully. The two bind
  modes were deletion followed by recreation and rename followed by
  recreation.
- The warm fixture used the pinned local image with no network and
  `--pull never`. Each repeat started a detached `sleep 60` container,
  executed `echo np-smoke-exec; uname -m`, verified the output, removed
  the container, and verified removal. Each pair used the median of three
  repeats.
- Idle sampling measured owned host process CPU and physical footprint
  over a 30-second window, allocated engine disk bytes, and one subsequent
  wake lifecycle. Pair 10 discovered no ctrs processes after the window,
  so idle CPU and footprint have nine complete pairs and remain
  preliminary.

Fresh API readiness is not equivalent to VM readiness. The ctrs daemon
answers the API before starting its VM, whereas Studio prepares its VM
before returning. `stopped-restart` has the same boundary difference.
Those rows are product-path observations, not boot-speed claims.

## Installed-default measurements

The ratio is the median within-pair ctrs/Studio ratio. The interval is
the harness's percentile bootstrap interval for that median over 2,000
resamples. Pairs alternate engine order.

| Measurement | ctrs median | Studio median | Median paired ratio (95% bootstrap interval) | Pairs |
| --- | ---: | ---: | ---: | ---: |
| Fresh API ready | 0.559 s | 7.016 s | 0.080 (0.047–0.084) | 10 |
| Stopped restart API ready | 0.109 s | 2.376 s | 0.045 (0.038–0.050) | 10 |
| Warm container start | 22.2 ms | 155.1 ms | 0.140 (0.131–0.183) | 10 |
| Warm verified exec | 16.1 ms | 31.2 ms | 0.515 (0.513–0.531) | 10 |
| Warm container remove | 16.0 ms | 63.3 ms | 0.285 (0.145–0.428) | 10 |
| Warm start + exec + remove | 54.1 ms | 263.4 ms | 0.208 (0.190–0.262) | 10 |
| Idle wake container start | 21.8 ms | 151.8 ms | 0.146 (0.115–0.167) | 10 |
| Idle wake verified exec | 16.1 ms | 31.7 ms | 0.512 (0.500–0.523) | 10 |
| Idle wake start + exec + remove | 68.2 ms | 288.3 ms | 0.268 (0.206–0.315) | 10 |
| Allocated engine disk | 436.1 MiB | 1,042.0 MiB | 0.419 (0.418–0.419) | 10 |
| Idle CPU, cores | 0.00629 | 0.00840 | 0.735 (0.675–0.816) | 9 |
| Idle physical footprint | 357.1 MiB | 573.4 MiB | 0.623 (0.622–0.628) | 9 |

Footprint is sampled host process footprint. It is not energy use or
whole-system memory accounting. Intervals describe this host and fixture
only.

## Per-pair warm lifecycle samples

Each value is the median of three repeats in milliseconds. The paired
ratio uses each pair's values.

| Pair | ctrs | Studio | ctrs/Studio |
| ---: | ---: | ---: | ---: |
| 1 | 52.663 | 306.320 | 0.172 |
| 2 | 53.988 | 368.064 | 0.147 |
| 3 | 54.195 | 245.701 | 0.221 |
| 4 | 63.019 | 303.369 | 0.208 |
| 5 | 54.467 | 284.033 | 0.192 |
| 6 | 53.032 | 186.230 | 0.285 |
| 7 | 54.120 | 266.983 | 0.203 |
| 8 | 53.948 | 180.812 | 0.298 |
| 9 | 54.646 | 208.272 | 0.262 |
| 10 | 54.082 | 259.787 | 0.208 |

## Matched-resource rejection

The matched cohort configured ctrs with 4 vCPUs and
`CTRS_MEMORY_MIB=4888`. Studio kept its 4 vCPUs and 4,096 MiB installed
configuration. All underlying cell samples completed and both quiet gates
passed, but no pair was admitted. ctrs reported 5,124,390,912 bytes of
memory in the `fresh-root` and `stopped-restart` cells and
5,000,904,704 bytes in the `warm-lifecycle` and `idle` cells. Studio
reported 4,129,034,240 bytes throughout. The memory ratio was 1.241 in
the `fresh-root` and `stopped-restart` cells and 1.211 in the
`warm-lifecycle` and `idle` cells, above the 1.01 admission limit. Both
engines reported 4 vCPUs.

The runner rejected all 40 cell-pair combinations. No matched-resource
performance result exists. A future run must first reconcile the ctrs
memory ceiling, guest reserve, and API-reported `MemTotal`.

## Reproduce

Run these commands from a checkout that contains the handoff harness, on
a quiet arm64 Mac:

```sh
python3 bench/native/smol_shootout.py pins \
  --dir .work/tmp/smol-studio-pins --fetch
python3 bench/native/smol_shootout.py smoke \
  --pins-dir .work/tmp/smol-studio-pins --bind-cycles 15 \
  --out .work/tmp/smol-shootout/smoke
python3 bench/native/smol_shootout.py bench \
  --pins-dir .work/tmp/smol-studio-pins --cohort installed-default \
  --pairs 10 --cells fresh-root,stopped-restart,warm-lifecycle,idle \
  --out .work/tmp/smol-shootout/installed-default
python3 bench/native/smol_shootout.py bench \
  --pins-dir .work/tmp/smol-studio-pins --cohort matched \
  --pairs 10 --cells fresh-root,stopped-restart,warm-lifecycle,idle \
  --out .work/tmp/smol-shootout/matched
```

The run's machine-local raw outputs were `.work/tmp/smol-shootout/smoke`,
`.work/tmp/smol-shootout/installed-default`, and
`.work/tmp/smol-shootout/matched`, with pins in
`.work/tmp/smol-studio-pins`. Those paths are disposable scratch; their
raw samples, summaries, host facts, perf-gate receipts and pin
verification are preserved compressed at
`docs/evidence/smol-studio-macos-m1-2026-12-17-raw.tar.xz`. Rerun the
commands to produce complete raw JSONL, process samples, and gate
receipts.

## Scope

No W1–W9 application, network, durability, build-throughput, or
file-watcher performance cohort was run here. Do not infer overall
parity, a ranked architecture recommendation, or a mechanism for the
lifecycle gap from this record. The matched-resource question remains
unresolved.
