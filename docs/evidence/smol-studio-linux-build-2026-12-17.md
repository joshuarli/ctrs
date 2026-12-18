# Smol Studio headless shootout: offline build pilot (2026-12-17 PT)

**10/10 matched pairs passed.** The no-cache build and load of the
same small runnable image took a median **323.5 ms vs. 602.7 ms**
(ctrs vs. patched Studio) after both default builders were ready.
ctrs/Studio paired elapsed ratio: **0.542×**
(95% paired bootstrap 0.525–0.560).
This describes one hosted runner and one fixture, not a general build
speed or resource-matched result.

## What was held fixed

- [Exact workflow](https://github.com/joshuarli/ctrs/blob/86c3233ce0229d9e4eedaaac1394980e219b3d5f/.github/workflows/ctrs-smol-linux-build-20261217.yml),
  [job](https://github.com/joshuarli/ctrs/actions/runs/50216800281/job/154874424723)
  and [raw logs and samples](https://github.com/joshuarli/ctrs/actions/runs/50216800281/artifacts/17191528100).
- Same disposable x86-64 Ubuntu/KVM runner within each pair: AMD EPYC
  7763, four assigned CPUs, host kernel `7.0.0-1020-azure`. This is
  a separate allocation from the [lifecycle measurements](https://github.com/joshuarli/ctrs/pull/108);
  do not pool data or compare against the earlier unseeded build attempt.
- Published ctrs `4a262b94b927e57da7f7b5b7a48a554fc6af72ed` and source-built Studio
  `9980c2f1e7f4c24fe2f9d39f5e6f14c8b820cdc1`; the same packages as the lifecycle pilot.
  Same Docker `29.10.0 fdd4b8e`, Buildx `v0.39.0` at
  `360040a78d6113dc84e5d4dcdf0f438e1be7a41f`, and explicit isolated
  Unix endpoints throughout.
- Stage only ctrs's required BuildKit bootstrap via a Linux/amd64 OCI archive,
  with its original registry index, platform manifest, config and all
  selected layers byte-checked. Archive SHA-256
  `3839a2fc54c84fa4056f6df4da4112ea6506490a85270f2086ec14f8d7818c52`;
  index `aa632b921ef07411d2cb77292cd34213d4f7b384001d6fceef1e1f25bf9752bb`,
  manifest `a521fc1fd903a46c611c733dd692548512232fba2e0386d6055846a903d05a71`,
  config `04715b97f7210e7d3fa070701cc44fbd15b2bfceeecf060b2bbba8237c60a9fb`.
  This uses ordinary OCI import; ctrs's pin remained enforced. Studio
  already includes its builder inside the guest. Neither timed build
  requires a registry pull.
- Both reported default driver `docker` and BuildKit `v0.35.0` in
  all attempts. The worker and storage paths still differ: ctrs's
  managed OCI worker versus Studio/Moby's containerd worker in its VM.
  Their engines reported roughly 16 GiB and 4 GiB respectively, both
  four CPUs. These are observed defaults, **not enforced equal budgets**.
- Identical no-network `FROM scratch` context: 109-byte Dockerfile,
  a 26,008-byte statically linked musl witness (SHA-256
  `9f60db4184b63f14393e5a96eecca598f9ddef8a996141fa60d8ca94a66b4c61`),
  and a 2,359,296-byte payload. Each builder had a verified warm-up.
  The timed command then ran the Dockerfile's check step and performed
  `buildx build --load --no-cache --pull=false --network=none`.
  It includes context upload and export/load, not engine or builder
  bootstrap. After timing each result ran from the loaded Linux/amd64
  image, returned the exact payload SHA-256
  `7e672126f8614a553f9325ae480fb4e3728b1ca33acf9fdfc0b9c5dbc32713be`, and left no run-owned
  workload container.

## Samples

Wall milliseconds. Alternating AB/BA on one runner, one engine at a time,
starting each arm with its own fresh persisted state and then warming its
builder. Step cache is disabled in the timed build; it is not a cold
daemon, cold storage/page cache or fresh builder.

| Pair | First | ctrs (ms) | Studio (ms) |
|---:|---|---:|---:|
| 1 | ctrs | 325.285 | 625.518 |
| 2 | Studio | 321.448 | 643.955 |
| 3 | ctrs | 355.316 | 604.584 |
| 4 | Studio | 353.995 | 605.943 |
| 5 | ctrs | 329.681 | 590.204 |
| 6 | Studio | 315.284 | 592.907 |
| 7 | ctrs | 312.300 | 588.939 |
| 8 | Studio | 317.357 | 614.722 |
| 9 | ctrs | 325.923 | 580.032 |
| 10 | Studio | 321.758 | 600.915 |

The ratio is the geometric mean of the within-pair ctrs/Studio times,
with 10,000 complete-pair bootstrap resamples. It only describes repeatability
on this host. This scratch fixture includes a copy and verified execution
rather than compilation or dependency resolution of a representative
application.

## What a controlled comparison would require

Keep a shipped/default cohort separate. For a matched-resource cohort,
use one quiet, dedicated native x86-64 Linux/KVM host (no nested or shared
runner ranking). Pin the same client, fixture bytes, filesystem/storage
placement and exact cache state. Enforce and verify the same four-CPU
and 4 GiB host cgroup ceilings over each whole product, including the
daemon, VM, relays and builder. Report guest CPU/memory limits separately:
guest-visible memory and whole-host charged memory are not interchangeable.
Record CPU time, memory peak, disk bytes and end-to-end time at those
same scopes. Use the same tested data-survival/restart contract and
disclose any unverified flush/durability equivalence rather than mixing
those cells. Retain the current default builders as one measured product
path; a controlled builder comparison would separately match worker,
bootstrap and cache policies before attributing a difference to the
engine. No dedicated host or new resource policy was used in this pilot.
