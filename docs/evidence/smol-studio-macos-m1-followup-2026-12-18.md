# Smol Studio macOS follow-up on Apple M1 (2026-12-18 PT)

This is the focused follow-up to the
[first-pass macOS comparison](smol-studio-macos-m1-2026-12-17.md). The
owner authorized exactly five items: fix matched-resource memory
admission, measure true cold first-use latency, investigate Smol's
filesystem architecture (CTRS-250 at full scale, CTRS-251 kernel
extraction, file-watcher workloads), run representative Rust build and
concurrency workloads, and preserve the raw evidence. The architectural
verdict was given in advance: no pivot toward smolvm/Moby; the purpose is
selective technology acquisition, especially libkrun virtualization and
filesystem transport.

## 1. Matched-resource memory admission, fixed

The first-pass cohort rejected every matched pair: ctrs appeared to expose
21–24% more guest memory than Studio. Two distinct defects produced that
result, and both are fixed in the harness.

**Fixed-reserve calibration was wrong.** The harness configured the ctrs
VM ceiling as the matched memory target plus a constant 950 MiB reserve.
That constant was calibrated against a large OrbStack VM. The ctrs guest's
reservation — VM memory size minus post-boot `MemTotal` — is
scale-dependent, not fixed: the probe series preserved in the raw
tarball measures 94 MiB at a 3.9 GiB ceiling, 96 MiB at 4.1 GiB, 118
MiB at 4.9 GiB, and 174 MiB at 8 GiB — roughly 22–24 MiB per GiB of
ceiling. At the Studio scale (about 4 GiB) the 950 MiB constant
overshoots the true reservation by almost an order of magnitude.

**Pre-boot identity capture overstated ctrs memory.** ctrs boots its VM
lazily. Before the first useful work wakes the guest, `/info` reports the
configured memory ceiling as `MemTotal`; after the boot it reports the
guest's post-boot `MemTotal`. Admission samples captured at API readiness
therefore read the ceiling, inflating ctrs memory by the full reservation
even if the calibration had been right.

The replacement harness measures the reservation empirically once per
run: it boots one throwaway ctrs VM at a trial ceiling (target plus 192
MiB headroom), wakes it, reads the post-boot `MemTotal`, and derives the
ceiling that lands the guest on the target (`ceiling = target +
reservation`, rounding up to MiB). Post-boot `MemTotal` is stable across
balloon states — identical immediately, five, and fifteen seconds after
boot — so a single measurement transfers. Pair-gate identities are now
captured after an explicit wake, and the original at-readiness identity
is preserved separately as `identity_at_ready` for the API-readiness
evidence.

Result across every scored pair in all follow-up cohorts: zero
`resource_mismatch` rejections. ctrs reported a constant 4,138,610,688
bytes against Studio's constant 4,129,034,240 — a ratio of 1.0023,
inside the 1% gate — with identical vCPU counts of 4. The matched cohort
now produces valid paired ratios, and the first-pass lifecycle result
holds under matched resources: the warm start + exec + remove median was
54.2 ms on ctrs against 250.4 ms on Studio, median paired ratio 0.224
(95% bootstrap interval 0.183–0.263) over 10 pairs — statistically
indistinguishable from the installed-default 0.208 (0.190–0.262), so the
lifecycle advantage is not a resource artifact. Fresh API readiness and
stopped restart likewise reproduced (ratios 0.080 and 0.048).

## 2. True cold first-use latency

The first pass compared API readiness (0.559 s versus 7.016 s), which is
not a VM-boot comparison: ctrs answers its API before booting anything,
while Studio prepares its VM before returning. The `cold-first-use` cell
measures the honest boundary for both engines: from a fully stopped
engine with a pre-loaded pinned image, the time until a container
produces verified output. `api_ready_s` and `first_run_s` break the total
into endpoint readiness and the first verified run.

Scored over 10 interleaved matched pairs, engine fully stopped to
verified container output:

| Measurement | ctrs median | Studio median | Median paired ratio (95% interval) |
| --- | ---: | ---: | ---: |
| Cold total, stopped engine to verified output | 0.238 s | 2.386 s | 0.100 (0.095–0.105) |
| API readiness component | 0.045 s | 2.109 s | 0.020 (0.018–0.029) |
| First verified run component | 0.193 s | 0.241 s | 0.798 (0.689–1.001) |

The decomposition is the mechanism story. ctrs' lazy VM boot plus first
run costs 0.19 s, so even charging the entire boot to the first use, the
cold total is a tenth of Studio's. The first-run component itself is
statistically parity (interval reaches 1.001): once both VMs are
booting, a first container run costs roughly the same. Studio's cold
cost is dominated by its eager VM preparation, which the API boundary
hides in the first-pass readiness rows.

## 3. Filesystem architecture

This is the item with the most technology-acquisition weight. Both
engines independently implement the same notification architecture:
a host-side FSEvents watcher forwards changes into the guest, where a
patched kernel interface fires Linux fsnotify events on the affected
inodes, so inotify watchers inside containers wake for host-side edits.
ctrs: `crates/ctrs/src/daemon/fsevents.rs` → wire `Msg::HostFsEvents` →
guest write to `/proc/ctrs/fsnotify` (kernel patches 0006/0012). smolvm:
host `notify` watcher → 25 ms burst-batched queue with a SQLite-backed
reconcile scan → vsock `AgentRequest::FsNotify` → guest write to
`/proc/smolvm-fsnotify` (libkrunfw kernel patch).

The coherence contract differs, and it is measurable.

### 3.1 Notification latency: parity, ctrs marginally ahead

Scored over 10 matched pairs, 12 create plus 12 edit trials per sample,
every event observed on every scored sample on both engines:

| Measurement | ctrs median | Studio median | Median paired ratio (95% interval) |
| --- | ---: | ---: | ---: |
| Host write → inotify event, file creation | 14.1 ms | 15.6 ms | 0.915 (0.858–0.950) |
| Host write → inotify event, file edit | 14.0 ms | 15.6 ms | 0.893 (0.880–0.904) |

Both architectures deliver host-edit notifications in about 15 ms end to
end. For watcher-driven dev workflows the notification path itself is
not a differentiator; the difference is what the watcher can conclude
from it (3.3).

### 3.2 Write throughput: Studio's caching wins small-file writes

Scored over 10 matched pairs; each value is the median pass time to
overwrite 1,000 existing 1 KiB files in rotating order:

| Filesystem | ctrs median | Studio median | Median paired ratio (95% interval) |
| --- | ---: | ---: | ---: |
| Host bind | 188.1 ms | 138.1 ms | 1.358 (1.315–1.770) |
| Container layer | 21.9 ms | 19.8 ms | 1.097 (1.086–1.126) |
| Named volume | 24.3 ms | 18.7 ms | 1.289 (1.224–1.335) |

Studio is consistently faster on steady-state small-file overwrites —
36% on host binds, and surprisingly also on container layers (10%) and
named volumes (29%) that never leave the guest. The probe recorded the
same filesystem types on both engines (overlay layer, virtiofs bind,
ext4 volume), so the layer/volume gap is not a filesystem-type
difference. The bind result fits the caching architecture:
writeback-friendly caching absorbs round-trips that ctrs' coherent
transport pays synchronously. The layer and volume results do not
involve host filesystem transport at all, so they point at a guest-local
storage difference (disk-image writeback or durability semantics) that
this spike did not profile; treat them as measured fact with
unattributed mechanism. Note the tension with 3.5,
where the much larger create-heavy kernel extraction ran 2.6× faster on
ctrs: overwrite-heavy and create-heavy workloads punish opposite sides
of the caching tradeoff.

### 3.3 Cache coherence: Studio's guest stat view lags host writes by seconds

The decisive difference is not event delivery but attribute coherence.
Direct experiment on the pinned engines, writing a file on the host and
polling the guest view through `stat`:

- ctrs: the new mtime and content are visible in the guest at every
  probe delay, including 50 ms after the write.
- Studio: in a populated workspace tree, the guest's stat view of the
  edited file remained stale for between one and two seconds after the
  host write, and individual writes were observed still invisible four
  seconds later in one trial.

The user-visible consequence is a silent-build-correctness defect in the
dev inner loop. In a cargo workspace bind-mounted from the host, appending
a newline to `src/main.rs` on the host and immediately running
`cargo build` produced **no recompilation** on Studio: cargo stats the
sources, sees unchanged mtimes, and concludes nothing is dirty. The
binary is stale and nothing reports it. The rebuild only happened once
roughly two seconds had elapsed between edit and build. On ctrs the same
immediate rebuild recompiled correctly at every probe delay.

Mechanism attribution, with the confidence labeled:

- Confirmed from in-tree source: ctrs' injection invalidates cached
  attributes (`fuse_invalidate_attr_mask`), drops affected page cache,
  and invalidates dentries before firing fsnotify (kernel patches
  0006/0012), so the next stat round-trips to the host and coherence
  holds within the notification latency.
- Confirmed from upstream source: libkrun's virtiofs carries custom
  caching flags smolvm uses, including negative-dentry caching with a
  one-second lifetime (`KRUN_VIRTIOFS_FLAG_NEGATIVE_ENTRIES`), explicitly
  predicated on the watcher dropping guest entries when the host creates
  names. smolvm's host queue batches bursts over a 25 ms window and its
  reconcile pass walks mounted trees into a SQLite snapshot, so queuing
  delay grows with tree size.
- Hypothesis consistent with the measurements: positive attribute caching
  in libkrun's virtiofs is not invalidated by the fsnotify injection (or
  the invalidation itself queues behind the reconcile scan), so stat
  coherence lags event delivery by one to two seconds or more in large
  trees. The inotify *event* arrives in ~14 ms while the *attributes*
  cargo depends on are still stale — meaning even a watcher-triggered
  build can read stale metadata and skip required work.

The measurement harness therefore scores the incremental-build workload
as the honest end-to-end cost: time from the host-side edit until cargo
has verifiably recompiled and rewritten the binary, retrying no-op builds
rather than hiding the propagation inside an artificial settle delay.
Validation shape: ctrs converged in one build attempt; Studio needed six.

Corroborating evidence fell out of the measurement harness itself. The
first scoring attempt recreated the same host bind path per sample
(delete plus recreate, fresh container each time), and the guest
filesystems on **both** engines intermittently resolved the mount
against the stale pre-recreation inode: probes hit `ENOENT` creating
directories and inotify watches silently observed the deleted directory.
The invalid arm-samples split across both engines — ctrs 4 fs-write plus
4 watch samples, Studio 7 fs-write samples — so neither transport is
immune. This is the CTRS-250 disease pattern — a bind of a
just-recreated Mac path resolving to the deleted directory — arising
incidentally in ordinary sequential use on both transports. The
measurements above use unique
bind paths per sample, which is the correct steady-state design (and
matches the ticket's own observation that fresh paths never fail).

### 3.4 CTRS-250 at 300 cycles: clean on both engines; the disease is access-pattern-dependent

The shootout's bind-identity regression ran at its full 300 cycles in
both modes (delete/recreate and rename/recreate, `spec.json` written
into the new directory before `docker run` and verified in-container
10–20 ms later) on both engines with zero failures — 600 container
executions per engine. This extends the first pass's 15-cycle smoke to
the fixture's intended scale.

It does not close CTRS-250. The ticket's original reproduction was 12
concurrent workers on a separate case-sensitive APFS volume, where
209/300 failed; even its one-worker case failed 11/15. The shootout
fixture is sequential on the boot volume — and yet the same disease
still surfaced incidentally in the harness's tighter watch/write
recreation pattern (3.3). The accurate reading: the disease is real,
timing-sensitive, and dependent on access pattern; the 300-cycle fixture
result bounds but does not refute it. While this follow-up was being
written, the CTRS-250/CTRS-251 lane landed on main (#117) with the
eviction-dependent root causes and kernel fixes; the shootout measured
the pinned `release-4a262b94`, which predates them, and its clean
sequential results are consistent with that lane's own observation that
the base passes without eviction pressure. The incidental same-path
reproduction additionally records one independent manifestation against
Studio's transport, which no ctrs kernel patch can affect.

### 3.5 CTRS-251 kernel extraction: passed once on both engines

The actual CTRS-251 workload — streaming the pinned, checksum-verified
`linux-6.18.67.tar.xz` (SHA-256
`5101aecb9198c8153f6915b5f5186333b8e5f01b7f19ae465f39c14dc3a0a54c`,
1,621,401,600 uncompressed bytes) through `tar` into a fresh writable
macOS host bind — completed on both engines with exit 0, empty stderr,
and all spot-checked paths present:

- ctrs: 91,261 files extracted in 46.0 s.
- Studio: 91,249 files extracted in 117.9 s.

The 12-file count delta between the arms did not survive replication. A
ground-truth pass (recording every non-directory entry in the tarball,
then diffing the host-visible tree by name) reproduced both engines at
identical counts — 91,261 entries each, ctrs 46 s, Studio 111 s — with
the same 13 entries absent on **both**: case-colliding pathname pairs
such as `xt_connmark.h`/`xt_CONNMARK.h` and the `Z6.0` litmus-test
family, which any case-insensitive APFS host bind merges regardless of
engine. The original Studio run's lower count is a measurement artifact
of the walk, not transport loss; treated as noise absent further
evidence. The replication record — exact missing pathnames per arm — is
preserved as `smol-shootout/extract-repro.json` in the raw tarball, and
the case collision is worth remembering for any macOS host-bind
workflow: the kernel source tree cannot be extracted losslessly onto
default APFS by any engine.

This does **not** close CTRS-251 — and the measurements here never
could. The ticket describes intermittent directory-identity loss during
delayed metadata restoration, and the #117 lane's root cause is
eviction-dependent: Apple's virtiofs server renumbers a directory inode
after the guest forgets it, so tar's device-plus-inode identity check
fails only when an eviction lands mid-extraction. That is exactly why
one pressure-free sequential pass exits 0 on both engines, matching the
#117 lane's own base-passes-without-cache-drops control. What the run
establishes: the failure is not deterministic at full kernel scale on
the pinned ctrs release
`release-4a262b94b927e57da7f7b5b7a48a554fc6af72ed`, and a heavy
small-file extraction workload is ~2.6× faster on ctrs' coherent
transport than on Studio's caching one — the opposite direction from the
overwrite-microbenchmark result in 3.2, which is exactly the kind of
workload-dependence that motivated this investigation.

## 4. Rust build and concurrency workloads

Workload: a clean offline `cargo build --release --frozen` of hyperfine
2.0.0 from the pinned source with a vendored crate archive (no network,
`--network none`), verified by `hyperfine --version` output, in a
host-bind workspace so filesystem transport is part of the measurement.
The incremental build appends a newline to `src/main.rs` on the host,
then requires cargo's compile log and an advanced binary mtime — evidence
that recompilation happened, not that the produced artifact carries the
edit. Owner review (2026-12-18) corrected this: the harness now makes a
semantic source edit instead (a marker retagged into hyperfine's clap
about text) and requires the rebuilt binary's own `--help` output to
prove it was compiled from the edited source. The numbers below are the
newline-fixture measurements; the central comparison is unaffected
because both engines faced the same gate, but future runs use the
stronger verification.
Concurrency cells run 1, 4, and 8 independent workspaces as parallel
containerized builds and measure makespan. Both engines ran 4 matched
vCPUs.

Scored over 8 matched pairs (clean plus incremental per pair, binary
output verified each build):

| Measurement | ctrs median | Studio median | Median paired ratio (95% interval) |
| --- | ---: | ---: | ---: |
| Clean offline release build | 22.6 s | 21.8 s | 1.039 (0.985–1.065) |
| Incremental, edit-to-correct-binary end to end | 8.8 s | 14.0 s | 0.627 (0.618–0.639) |

Clean compile throughput is near parity — the point estimate is close
to 1, but the interval extends to 1.065, beyond the paired 95% upper
bound of 1.03 that this repository's performance campaign requires for
qualified parity, so parity here is indicative rather than established.
That is the expected shape for a compile that reads sources once and
writes objects locally inside the workspace: the CPUs are the same and
the filesystem transport is not the bottleneck. The incremental
result is the coherence story quantified: ctrs recompiled
correctly in exactly one build attempt in all 8 pairs; Studio needed
exactly 6 attempts in all 8 pairs — five no-op builds racing the
propagation window, then the real one. Even if a user never notices the
silent no-op, the end-to-end cost of a correct edit-rebuild iteration is
37% lower on ctrs; and a user who runs the build once, trusts it, and
tests the stale binary pays much more.

Scored over 3 matched pairs each (makespan of N independent concurrent
containerized clean builds):

| Measurement | ctrs median | Studio median | Median paired ratio (95% interval) |
| --- | ---: | ---: | ---: |
| `build-parallel-1` makespan | 23.0 s | 22.4 s | 1.028 (0.978–1.079) |
| `build-parallel-4` makespan | 69.5 s | 74.4 s | 0.933 (0.809–1.305) |
| `build-parallel-8` | failed all 3 pairs | failed all 3 pairs | n/a — saturated on both engines |

`build-parallel-1` reproduces the clean-build result, with the same
near-parity caveat (interval to 1.079). At `build-parallel-4` the
intervals overlap widely across 3 pairs (the pair ordering even
inverted once): 3 pairs cannot support a definitive scaling claim, and
none is made — no engine difference is demonstrated at this sample
size, in either direction.

`build-parallel-8` did not complete on **either** engine in any pair.
The failure mode is guest memory exhaustion, demonstrated rather than
inferred: a diagnosis run on ctrs (same matched 4 GiB guest, same
pinned inputs, log preserved as
`smol-shootout/parallel8-memory-diagnosis.log` in the raw evidence
tarball) captured guest `MemAvailable` collapsing from 3.78 GiB to a
sustained 6–50 MiB within 84 seconds of launch, `SwapFree` reading 0
throughout, and the guest OOM killer SIGKILLing rustc
(`signal: 9, SIGKILL: kill` in four of eight cargo outputs; the other
four builds finished in ~4 min 20 s each). The cohort failures were
correspondingly erratic — cargo exit 101 in minutes on some samples,
the 1,200 s harness timeout on others — exactly the marginal-pressure
signature. Eight concurrent release builds of a real Rust crate do not
fit in a 4 GiB guest; on this 8 GiB host no larger matched guest is
available, so the honest scaling statement for this machine ends at 4
jobs. This is a workload-versus-resource result, not an engine result:
both engines saturate identically because the memory ceiling, not the
engine, is binding.

The concurrency conclusion for fleet purposes: at feasible concurrency
on a small Mac the engines are equivalent per unit of compile work;
ctrs' lifecycle and incremental-iteration advantages dominate the
developer-loop economics instead.

## 5. Supplementary matched-resource idle measurements

Not one of the five authorized items, but the fixed admission made the
matched idle comparison meaningful for the first time. Sampled over a
30-second window per pair; process discovery intermittently failed to
identify owned processes (a pre-existing harness fragility the first
pass also hit), so CPU and footprint have four complete pairs and are
preliminary:

| Measurement | ctrs median | Studio median | Median paired ratio (95% interval) | Pairs |
| --- | ---: | ---: | ---: | ---: |
| Idle physical footprint | 293 MiB | 683 MiB | 0.423 (0.168–0.450) | 4 |
| Idle CPU, cores | 0.0245 | 0.0082 | 2.785 (0.676–3.397) | 4 |
| Allocated engine disk | 734 MiB | 2,205 MiB | 0.333 (0.333–0.333) | 8 |
| Post-idle wake lifecycle | 151 ms | 273 ms | 0.479 (0.257–0.907) | 8 |

The footprint and disk results are consistent with the first pass's
installed-default direction even under matched resources: ctrs leaves a
smaller resident footprint and allocates about a third of the disk (the
disk state here includes the additionally loaded Rust toolchain image on
both engines). The idle-CPU ratio is noisy — the interval spans parity —
and is reported only because hiding it would selective-report the wins;
it may reflect real background cost in ctrs' FSEvents/watch machinery or
discovery noise, and it deserves one careful measurement before any
conclusion. Engines were otherwise quiescent: no containers running
during the windows.

## 6. Raw evidence preservation

Every scored sample, correctness identity, host fact, perf-gate receipt
and fixture checksum behind this report is preserved compressed at
`docs/evidence/smol-studio-macos-m1-followup-2026-12-18-raw.tar.xz`
(SHA-256 `e3234dd200d4ed10e2c470848342c997f04585834fce6351a0aa208f87f077b5`,
38 KiB), in the same layout as the first-pass archive:

- `smol-shootout/cohort-{a,a2,b,c}/` — every follow-up cohort's
  `raw.jsonl` (per-arm samples with admission identities, full metrics,
  correctness gates and failure detail), `summary.json`/`summary.md`,
  `host.json`, and pre/post perf-gate receipts. `cohort-a` additionally
  preserves the invalid same-path samples that reproduce the CTRS-250
  disease pattern on both engines (3.3).
- `smol-shootout/validation-{1,2,3,4}/` — the harness qualification
  runs, including validation-1's watcher-handshake failure before its
  fix.
- `smol-shootout/smoke-full/smoke.json` — the CTRS-250 300-cycle
  bind-identity results and CTRS-251 kernel-extraction records.
- `smol-shootout/memory-probe-validation.json` — the calibration
  measurements behind 1: post-boot guest `MemTotal` stability across
  balloon states and ceiling scales.
- `smol-shootout/parallel8-memory-diagnosis.log` — the guest memory
  pressure capture behind the `build-parallel-8` saturation finding,
  with per-workspace cargo outcomes.
- `smol-shootout/extract-repro.json` — the extraction ground-truth
  replication of 3.5: per-arm entry counts and exact missing pathnames.
- `smol-shootout/pins-verify.json` — checksum verification of all 21
  pinned artifacts — and `smol-shootout/fixture-verify.json` — the
  hyperfine source, vendored crate archive, and kernel source tarball —
  regenerated against the final inputs at archive time.

The first-pass raw evidence is likewise preserved at
`docs/evidence/smol-studio-macos-m1-2026-12-17-raw.tar.xz`. With both
tarballs in the tree, the disposable scratch inputs under
`.work/tmp/smol-shootout/`, `.work/tmp/sm/`, and the engine roots were
deleted; the pinned inputs under `.work/tmp/smol-studio-pins` (1.3 GiB)
remain reproducible from `bench/native/smol-studio-macos.pins.json` and
were cleaned as well.

## Conditions and reproduction

- Host: macOS 27.2.1 build 26B131, Apple M1, 8 cores, 8 GiB physical
  memory. `perf-gate-ready` exited 0 immediately before and after every
  scored cohort (receipts are in the raw evidence tarball); a busy host
  would have refused the run. One engine ran at a time, inside private
  roots, endpoints, Docker configuration, and state.
- Inputs: the pinned ctrs release
  `release-4a262b94b927e57da7f7b5b7a48a554fc6af72ed`, Studio v1.0.5,
  Docker CLI 29.10.0, Compose v5.7.1, buildx v0.39.0, all fetched
  artifacts checksum-verified against
  `bench/native/smol-studio-macos.pins.json`. Additional fixture pins for
  this follow-up: `python:3.13-slim-bookworm` and
  `rust:1.100.0-slim-bookworm` arm64 registry archives by digest,
  hyperfine 2.0.0 source with a vendored crate archive (offline,
  `--frozen`, `--network none`), and `linux-6.18.67.tar.xz` SHA-256
  `5101aecb9198c8153f6915b5f5186333b8e5f01b7f19ae465f39c14dc3a0a54c`.
- Matched resources: both engines at 4 vCPUs; ctrs memory probe-calibrated
  to a guest `MemTotal` within 0.23% of Studio's 4,129,034,240 bytes.
  Scored cells ran interleaved pairs alternating engine order.
- Harness: this tree's `bench/native/smol_shootout.py` at the follow-up
  commit. Exact cohort invocations, from the raw evidence:

  ```sh
  python3 bench/native/smol_shootout.py smoke \
    --pins-dir .work/tmp/smol-studio-pins --bind-cycles 300 \
    --out .work/tmp/smol-shootout/smoke-full
  python3 bench/native/smol_shootout.py bench \
    --pins-dir .work/tmp/smol-studio-pins --cohort matched --pairs 10 \
    --cells fresh-root,stopped-restart,warm-lifecycle,cold-first-use,idle,fs-writes,watch-latency \
    --out .work/tmp/smol-shootout/cohort-a
  python3 bench/native/smol_shootout.py bench \
    --pins-dir .work/tmp/smol-studio-pins --cohort matched --pairs 10 \
    --cells fs-writes,watch-latency --out .work/tmp/smol-shootout/cohort-a2
  python3 bench/native/smol_shootout.py bench \
    --pins-dir .work/tmp/smol-studio-pins --cohort matched --pairs 8 \
    --cells idle,build-rust --out .work/tmp/smol-shootout/cohort-b
  python3 bench/native/smol_shootout.py bench \
    --pins-dir .work/tmp/smol-studio-pins --cohort matched --pairs 3 \
    --cells build-parallel-1,build-parallel-4,build-parallel-8 \
    --out .work/tmp/smol-shootout/cohort-c
  ```

- `cohort-a` is the first scoring attempt; its fs-writes and
  watch-latency samples are the invalid same-path-recreation evidence of
  3.3, and its lifecycle/cold/idle rows are valid and reported. `cohort-a2`
  is the valid fs-write/watch scoring with unique bind paths. The first
  attempt's idle cell predates the `/usr/sbin/lsof` discovery fix, so its
  footprint/CPU rows are empty and idle was rescored in `cohort-b`.
- Cells below ten pairs are marked pilot by the harness's own convention;
  they are reported because the effect sizes and tight intervals carry
  the conclusion, and the pair count is printed with every number.

## Verdict for the spike's closing record

The follow-up changes nothing about the verdict and sharpens everything
about the mechanism map. ctrs' vertically integrated architecture wins
the fleet-relevant measurements that involve engine overhead — lifecycle,
cold start, notification delivery, correct incremental iteration — while
compile throughput itself is CPU-bound near parity (indicative, not
formally established). Smol's filesystem transport
is the one place it wins measurements (steady-state small-file writes),
and the same caching that wins them is what produces its silent-staleness
correctness defects. The technology-acquisition lesson is therefore not
"adopt libkrun/virtiofs caching" but the narrower one ctrs can use on its
own terms: caching is safe exactly as far as the injection path
invalidates what it reports, and ctrs' kernel patches already do that for
attributes, pages and dentries — which is why ctrs gets both coherence
and competitive notification latency, and where a write batching or
writeback path could close the overwrite gap without importing the
staleness. The guest-local volume/layer write gap (3.2) is the one
unattributed measurement worth a targeted look. CTRS-250 and CTRS-251
were closed on main in #117 while this follow-up was being written;
their sections here remain as the record of what the pinned release did
under this spike's workloads, consistent with the root causes that lane
established.
